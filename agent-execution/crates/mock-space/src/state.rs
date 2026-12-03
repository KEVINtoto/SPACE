use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_space_client::{
    error::{ApiFailure, ErrorDetail},
    models::*,
    network_policy::NetworkPolicyV1,
    sse::ServerFrame,
};
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::{HeaderMap, StatusCode, header};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::executor::{
    Backend, ExecutionError, ExecutionSandbox, LocalProcessBackend, SignalRequest, command_timeout,
    files::FileOutput,
};

#[derive(Clone)]
pub struct MockConfig {
    api_token: String,
    pub port_sessions_enabled: bool,
    pub operation_delay: Duration,
    pub session_ttl: Duration,
    pub attach_ttl: Duration,
    pub exited_process_ttl: Duration,
    pub retained_frames: usize,
    /// Inject an asynchronously failed create without allocating a sandbox.
    pub fail_create: bool,
    /// Number of delete operations refused while a suspend upload finalizes.
    pub suspend_upload_conflicts: usize,
}

impl MockConfig {
    pub fn new(api_token: impl Into<String>) -> Self {
        Self {
            api_token: api_token.into(),
            port_sessions_enabled: true,
            operation_delay: Duration::from_millis(5),
            session_ttl: Duration::from_secs(3600),
            attach_ttl: Duration::from_secs(900),
            exited_process_ttl: Duration::from_secs(900),
            retained_frames: 128,
            fail_create: false,
            suspend_upload_conflicts: 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MockSetupError {
    #[error("Mock SPACE needs a nonempty ASCII bearer token")]
    InvalidToken,
    #[error("Mock SPACE must retain at least one SSE frame")]
    EmptyReplayWindow,
    #[error("unable to initialize the Mock SPACE port proxy")]
    ProxyClient(#[from] reqwest::Error),
}

#[derive(Clone)]
pub struct MockSpace(Arc<Inner>);

struct Inner {
    config: MockConfig,
    state: Mutex<Store>,
    egress: reqwest::Client,
    shutdown: CancellationToken,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl MockSpace {
    pub fn new(config: MockConfig, backend: impl Into<Backend>) -> Result<Self, MockSetupError> {
        if config.api_token.is_empty() || !config.api_token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(MockSetupError::InvalidToken);
        }
        if config.retained_frames == 0 {
            return Err(MockSetupError::EmptyReplayWindow);
        }
        let egress = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self(Arc::new(Inner {
            state: Mutex::new(Store {
                backend: backend.into(),
                sandboxes: BTreeMap::new(),
                operations: HashMap::new(),
                pending: VecDeque::new(),
                sessions: BTreeMap::new(),
                idempotency: HashMap::new(),
                suspend_upload_conflicts: config.suspend_upload_conflicts,
            }),
            config,
            egress,
            shutdown: CancellationToken::new(),
        })))
    }

    pub fn local(config: MockConfig) -> Result<Self, MockSetupError> {
        Self::new(config, LocalProcessBackend)
    }

    /// Register a loopback listener to emulate forwarding to a guest port.
    pub fn register_port(
        &self,
        sandbox_id: &str,
        guest_port: u16,
        addr: SocketAddr,
    ) -> Result<(), ExecutionError> {
        if guest_port == 0 || addr.port() == 0 || !addr.ip().is_loopback() {
            return Err(ExecutionError::DockerTarget);
        }
        let mut state = self.lock();
        let sandbox = state
            .sandboxes
            .get_mut(sandbox_id)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        sandbox.ports.insert(guest_port, addr);
        Ok(())
    }

    /// End active attachments and cancel running test commands.
    pub fn shutdown(&self) {
        self.0.shutdown.cancel();
    }

    pub(crate) fn config(&self) -> &MockConfig {
        &self.0.config
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Store> {
        let mut state = self.0.state.lock().expect("mock state poisoned");
        state.advance();
        state
    }

    pub(crate) fn egress(&self) -> &reqwest::Client {
        &self.0.egress
    }

    pub(crate) fn sandbox_token(&self) -> CancellationToken {
        self.0.shutdown.child_token()
    }

    pub(crate) fn authenticated(&self, headers: &HeaderMap) -> bool {
        bearer_matches(headers, &self.0.config.api_token)
    }
}

pub(crate) struct Store {
    pub backend: Backend,
    pub sandboxes: BTreeMap<String, SandboxEntry>,
    pub operations: HashMap<String, OperationRecord>,
    pending: VecDeque<QueuedOperation>,
    pub sessions: BTreeMap<String, SessionEntry>,
    pub idempotency: HashMap<MutationKey, (Fingerprint, String)>,
    suspend_upload_conflicts: usize,
}

pub(crate) struct SandboxEntry {
    pub sandbox: Sandbox,
    pub execution: ExecutionSandbox,
    pub policy: Option<NetworkPolicyV1>,
    pub env: BTreeMap<String, String>,
    pub ports: BTreeMap<u16, SocketAddr>,
    pub cancel: CancellationToken,
    pub files: Arc<tokio::sync::Mutex<FileLedger>>,
}

type Fingerprint = [u8; 32];
pub(crate) type MutationKey = (&'static str, String);
pub(crate) type FileLedger =
    HashMap<MutationKey, (Fingerprint, Result<FileOutput, Fault>, Instant)>;

impl Store {
    pub fn sandbox(&self, id: &str) -> Result<&SandboxEntry, Fault> {
        self.sandboxes
            .get(id)
            .ok_or_else(|| Fault::missing("sandbox not found"))
    }

    pub fn running(&self, id: &str) -> Result<&SandboxEntry, Fault> {
        let sandbox = self.sandbox(id)?;
        if sandbox.sandbox.state != SandboxState::Running {
            let state = serde_json::to_value(sandbox.sandbox.state)
                .expect("sandbox lifecycle state serializes");
            let mut fault = Fault::new(StatusCode::CONFLICT, "conflict", "sandbox is not running");
            fault.detail("reason", "sandbox_not_running");
            fault.detail("state", state.as_str().unwrap_or("unknown"));
            let action = if sandbox.sandbox.state == SandboxState::Stopped {
                "start"
            } else {
                "wake"
            };
            fault.detail("wake", &format!("POST /v1/sandboxes/{id}:{action}"));
            return Err(fault);
        }
        Ok(sandbox)
    }

    pub fn replay(
        &self,
        key: &MutationKey,
        fingerprint: Fingerprint,
    ) -> Result<Option<String>, Fault> {
        self.idempotency
            .get(key)
            .map(|(old, id)| {
                if *old == fingerprint {
                    Ok(id.clone())
                } else {
                    Err(Fault::idempotency_conflict())
                }
            })
            .transpose()
    }

    pub fn accept(
        &mut self,
        id: String,
        kind: &str,
        effect: Effect,
        delay: Duration,
    ) -> SandboxOperationResponse {
        let operation_id = public_id("op");
        let now = Timestamp::now();
        let record = OperationRecord {
            id: operation_id.clone(),
            kind: kind.to_owned(),
            state: OperationState::Queued,
            target_type: Some("sandbox".to_owned()),
            target_id: Some(id.clone()),
            progress_message: "Operation queued".to_owned(),
            terminal_error_code: None,
            terminal_error: None,
            result: None,
            created_at: now,
            started_at: None,
            completed_at: None,
            updated_at: now,
        };
        self.operations.insert(operation_id.clone(), record);
        self.pending.push_back(QueuedOperation {
            operation_id: operation_id.clone(),
            ready: Instant::now() + delay,
            sandbox_id: id.clone(),
            effect,
        });
        SandboxOperationResponse {
            operation_id,
            sandbox_id: id,
            operation: None,
        }
    }

    pub fn operation_response(&self, operation_id: String) -> SandboxOperationResponse {
        let record = &self.operations[&operation_id];
        let operation = (!matches!(
            record.state,
            OperationState::Queued | OperationState::Running
        ))
        .then(|| record.clone());
        SandboxOperationResponse {
            operation_id,
            sandbox_id: record.target_id.clone().expect("sandbox operation target"),
            operation,
        }
    }

    fn advance(&mut self) {
        let ready = Instant::now();
        while self
            .pending
            .front()
            .is_some_and(|operation| operation.ready <= ready)
        {
            let operation = self.pending.pop_front().expect("ready operation");
            let result = self.apply(&operation.sandbox_id, operation.effect);
            let record = self
                .operations
                .get_mut(&operation.operation_id)
                .expect("queued operation record");
            let now = Timestamp::now();
            record.started_at = Some(now);
            record.completed_at = Some(now);
            record.updated_at = now;
            match result {
                Ok((state, action)) => {
                    record.state = OperationState::Succeeded;
                    record.progress_message = "Operation succeeded".to_owned();
                    record.result = Some(OperationResult::Sandbox {
                        sandbox_id: operation.sandbox_id,
                        state,
                        action,
                        controller_response: None,
                    });
                }
                Err(fault) => {
                    record.state = OperationState::Failed;
                    record.progress_message = "Operation failed".to_owned();
                    record.terminal_error_code = Some(fault.error.code);
                    record.terminal_error = Some(json!({"message": fault.error.message}));
                }
            }
        }
    }

    fn apply(
        &mut self,
        id: &str,
        effect: Effect,
    ) -> Result<(SandboxState, Option<SandboxAction>), Fault> {
        if let Effect::FailedCreate = effect {
            return Err(Fault::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "capacity_unavailable",
                "mock sandbox allocation failed",
            ));
        }
        let entry = self
            .sandboxes
            .get_mut(id)
            .ok_or_else(|| Fault::missing("sandbox not found"))?;
        if let Effect::Action(SandboxAction::Delete) = effect {
            if self.suspend_upload_conflicts != 0 {
                self.suspend_upload_conflicts -= 1;
                return Err(Fault::new(
                    StatusCode::CONFLICT,
                    "conflict",
                    "sandbox has a suspend-snapshot upload in flight; retry the DELETE after the snapshot finalizes",
                ));
            }
            entry.cancel.cancel();
            self.sessions.retain(|_, session| {
                if session.public.sandbox_id == id {
                    session.revoked.cancel();
                    false
                } else {
                    true
                }
            });
            self.sandboxes.remove(id);
            return Ok((SandboxState::Deleted, Some(SandboxAction::Delete)));
        }
        let sandbox = &mut entry.sandbox;
        let action = match effect {
            Effect::Create => {
                sandbox.state = SandboxState::Running;
                None
            }
            Effect::Patch(patch) => {
                if let Some(metadata) = patch.metadata {
                    sandbox.metadata = metadata;
                }
                if let Some(resources) = patch.resources {
                    sandbox.resources.vcpu = resources.vcpu.or(sandbox.resources.vcpu);
                    sandbox.resources.memory_mib =
                        resources.memory_mib.or(sandbox.resources.memory_mib);
                }
                if let Some(policy) = patch.network_policy {
                    entry.policy = match policy {
                        SandboxNetworkPolicyPatch::Set { policy } => Some(policy),
                        SandboxNetworkPolicyPatch::InheritTemplateDefault => None,
                    };
                }
                None
            }
            Effect::Action(action) => {
                sandbox.state = next_state(sandbox.state, action)?;
                if action == SandboxAction::Stop {
                    for session in self
                        .sessions
                        .values()
                        .filter(|session| session.public.sandbox_id == id)
                    {
                        if let Some(command) = &session.command {
                            command.cancel.cancel();
                        }
                    }
                }
                Some(action)
            }
            Effect::FailedCreate => unreachable!(),
        };
        sandbox.updated_at = Timestamp::now();
        Ok((sandbox.state, action))
    }
}

fn next_state(state: SandboxState, action: SandboxAction) -> Result<SandboxState, Fault> {
    use SandboxAction as A;
    use SandboxState as S;
    match (action, state) {
        (A::Pause, S::Running | S::Paused) => Ok(S::Paused),
        (A::Suspend, S::Running | S::Paused | S::Suspended) => Ok(S::Suspended),
        (A::Stop, S::Stopped | S::Running | S::Paused | S::Suspended) => Ok(S::Stopped),
        (A::Start, S::Stopped | S::Running)
        | (A::Resume, S::Paused | S::Running)
        | (A::Restore, S::Suspended | S::Running)
        | (A::Wake, S::Stopped | S::Running | S::Paused | S::Suspended) => Ok(S::Running),
        _ => Err(Fault::new(
            StatusCode::CONFLICT,
            "conflict",
            "sandbox action is invalid in this state",
        )),
    }
}

struct QueuedOperation {
    operation_id: String,
    ready: Instant,
    sandbox_id: String,
    effect: Effect,
}

pub(crate) enum Effect {
    Create,
    FailedCreate,
    Patch(UpdateSandboxRequest),
    Action(SandboxAction),
}

#[derive(Clone)]
pub(crate) struct SessionEntry {
    pub public: Session,
    pub revoked: CancellationToken,
    pub command: Option<Arc<CommandRuntime>>,
}

impl SessionEntry {
    pub fn expired(&self, now: Timestamp) -> bool {
        self.public.expires_at.is_some_and(|expiry| expiry <= now)
    }

    pub fn public(&self) -> Session {
        let mut public = self.public.clone();
        if public.state != SessionState::Revoked
            && let Some(command) = &self.command
        {
            public.state = command.session_state();
        }
        public
    }

    pub fn handle(&self) -> Command {
        let session = self.public();
        Command {
            process_id: session.id.clone(),
            session_id: session.id,
            sandbox_id: session.sandbox_id,
            state: session.state,
            attach: session.attach,
            created_at: session.created_at,
            updated_at: session.updated_at,
            expires_at: session.expires_at,
        }
    }

    pub fn refresh(&mut self, config: &MockConfig) -> Result<(), Fault> {
        if self.revoked.is_cancelled() || self.expired(Timestamp::now()) {
            let mut fault = Fault::new(StatusCode::CONFLICT, "conflict", "session has ended");
            fault.detail("reason", "session_ended");
            return Err(fault);
        }
        self.public.attach = Some(attachment(&self.public.id, self.public.kind, config)?);
        self.public.updated_at = Timestamp::now();
        Ok(())
    }
}

pub(crate) fn attachment(
    id: &str,
    kind: SessionKind,
    config: &MockConfig,
) -> Result<AttachInfo, Fault> {
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(|_| {
        Fault::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "attachment token could not be generated",
        )
    })?;
    let base = format!("/v1/sessions/{id}");
    let command = kind == SessionKind::Process;
    Ok(AttachInfo {
        url: format!("{base}/{}", if command { "attach" } else { "proxy" }),
        events_url: command.then(|| format!("{base}/events")),
        token: format!("dpt_{}", hex::encode(secret)),
        expires_at: expires_at(Timestamp::now(), config.attach_ttl),
        token_transport: if command {
            vec![
                "first_frame".to_owned(),
                "sec_websocket_protocol".to_owned(),
                "authorization_header".to_owned(),
            ]
        } else {
            vec![
                "authorization_header".to_owned(),
                "sec_websocket_protocol".to_owned(),
            ]
        },
    })
}

pub(crate) struct CommandRuntime {
    request: CreateCommandRequest,
    inner: Mutex<ProcessRecord>,
    changed: watch::Sender<()>,
    attached: AtomicBool,
    frame_limit: usize,
    pub cancel: CancellationToken,
}

#[derive(Default)]
struct ProcessRecord {
    process: Option<Process>,
    ended: Option<Instant>,
    signal: Option<mpsc::Sender<SignalRequest>>,
    next_event: u64,
    frames: VecDeque<(u64, ServerFrame)>,
}

impl CommandRuntime {
    pub fn new(
        request: CreateCommandRequest,
        frame_limit: usize,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            request,
            inner: Mutex::new(ProcessRecord::default()),
            changed: watch::channel(()).0,
            attached: AtomicBool::new(false),
            frame_limit,
            cancel,
        })
    }

    pub fn session_state(&self) -> SessionState {
        let inner = self.inner.lock().expect("process state poisoned");
        match (&inner.process, inner.ended) {
            (_, Some(_)) => SessionState::Closed,
            (Some(_), None) => SessionState::Open,
            _ => SessionState::Pending,
        }
    }

    pub fn process(&self, ttl: Duration, include_exited: bool) -> Option<Process> {
        let inner = self.inner.lock().expect("process state poisoned");
        let visible = inner
            .ended
            .is_none_or(|ended| include_exited && ended.elapsed() < ttl);
        if visible { inner.process.clone() } else { None }
    }

    pub fn retention_elapsed(&self, ttl: Duration) -> bool {
        self.inner
            .lock()
            .expect("process state poisoned")
            .ended
            .is_some_and(|ended| ended.elapsed() >= ttl)
    }

    pub fn claim(self: &Arc<Self>) -> Result<AttachmentGuard, Fault> {
        if self.attached.swap(true, Ordering::AcqRel) {
            let mut fault = Fault::new(
                StatusCode::CONFLICT,
                "conflict",
                "process session is already attached",
            );
            fault.error.retryable = true;
            return Err(fault);
        }
        Ok(AttachmentGuard(self.clone()))
    }

    pub async fn start(
        self: &Arc<Self>,
        id: &str,
        execution: ExecutionSandbox,
    ) -> Result<(), Fault> {
        if self
            .inner
            .lock()
            .expect("process state poisoned")
            .process
            .is_some()
        {
            return Ok(());
        }
        if self.request.pty.is_some() {
            return Err(Fault::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "SSE cannot start a command with a PTY",
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(Fault::missing("process was stopped"));
        }
        let budget = command_timeout(self.request.timeout.as_deref()).map_err(Fault::execution)?;
        let running = execution.spawn(&self.request).await.map_err(|_| {
            let mut fault = Fault::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "command could not be started",
            );
            fault.detail("reason", "command_not_started");
            fault
        })?;
        let pid = running.pid();
        let (sender, receiver) = mpsc::channel(8);
        {
            let mut inner = self.inner.lock().expect("process state poisoned");
            inner.process = Some(Process {
                process_id: id.to_owned(),
                pid,
                command: self.request.command.clone(),
                cwd: self.request.cwd.clone(),
                user: self.request.user.clone(),
                tag: None,
                state: None,
                exit_code: None,
                exit_status: None,
                signal: None,
                ended_at: None,
            });
            inner.signal = Some(sender);
            self.push(
                &mut inner,
                ServerFrame::ProcessStarted {
                    process_id: id.to_owned(),
                    pid: Some(pid),
                },
            );
        }
        let command = self.clone();
        let process_id = id.to_owned();
        tokio::spawn(async move {
            let exit = running
                .run(budget, command.cancel.clone(), receiver, |stderr, data| {
                    let mut inner = command.inner.lock().expect("process state poisoned");
                    let seq = inner.next_event + 1;
                    let frame = if stderr {
                        ServerFrame::Stderr { seq, data }
                    } else {
                        ServerFrame::Stdout { seq, data }
                    };
                    command.push(&mut inner, frame);
                })
                .await;
            let mut inner = command.inner.lock().expect("process state poisoned");
            let process = inner.process.as_mut().expect("running process");
            process.state = Some(ProcessState::Exited);
            process.exit_code = Some(exit.code);
            process.exit_status = Some(exit.status);
            process.signal = exit.signal;
            process.ended_at = Some(Timestamp::now());
            inner.ended = Some(Instant::now());
            inner.signal.take();
            command.push(
                &mut inner,
                ServerFrame::ProcessExited {
                    process_id,
                    exit_code: exit.code,
                    status: exit.status,
                    output_truncated: exit.output_truncated,
                },
            );
            // Keep the local fixture directory alive until its process shuts down.
            drop(execution);
        });
        Ok(())
    }

    fn push(&self, inner: &mut ProcessRecord, frame: ServerFrame) {
        inner.next_event += 1;
        inner.frames.push_back((inner.next_event, frame));
        if inner.frames.len() > self.frame_limit {
            inner.frames.pop_front();
        }
        self.changed.send_replace(());
    }

    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub fn next_frame(&self, cursor: u64, resumed: bool) -> NextFrame {
        let inner = self.inner.lock().expect("process state poisoned");
        if let Some((first, _)) = inner.frames.front()
            && ((cursor < first.saturating_sub(1)) || (resumed && cursor > inner.next_event))
        {
            return NextFrame::Resync(first - 1);
        }
        if let Some((id, frame)) = inner.frames.iter().find(|(id, _)| *id > cursor) {
            return NextFrame::Frame(*id, frame.clone());
        }
        if inner.ended.is_some() {
            NextFrame::End
        } else {
            NextFrame::Wait
        }
    }

    pub async fn signal(&self, signal: i32) -> Result<(), Fault> {
        let sender = self
            .inner
            .lock()
            .expect("process state poisoned")
            .signal
            .clone()
            .ok_or_else(|| Fault::missing("process not found"))?;
        let (result, receive) = oneshot::channel();
        sender
            .send(SignalRequest { signal, result })
            .await
            .map_err(|_| Fault::missing("process not found"))?;
        receive
            .await
            .map_err(|_| Fault::missing("process not found"))?
            .map_err(Fault::execution)
    }
}

pub(crate) struct AttachmentGuard(Arc<CommandRuntime>);

impl Drop for AttachmentGuard {
    fn drop(&mut self) {
        self.0.attached.store(false, Ordering::Release);
    }
}

pub(crate) enum NextFrame {
    Frame(u64, ServerFrame),
    Resync(u64),
    End,
    Wait,
}

#[derive(Clone, Debug)]
pub(crate) struct Fault {
    pub status: StatusCode,
    pub error: ApiFailure,
}

impl Fault {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            error: ApiFailure {
                code: code.to_owned(),
                message: message.into(),
                retryable: false,
                request_id: None,
                details: Vec::new(),
            },
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    pub fn missing(message: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn detail(&mut self, key: &str, value: &str) {
        self.error.details.push(ErrorDetail {
            key: key.to_owned(),
            value: value.to_owned(),
        });
    }

    pub fn idempotency_conflict() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "idempotency key was already used with a different request",
        )
    }

    pub fn execution(error: ExecutionError) -> Self {
        use std::io::ErrorKind as Io;
        match error {
            ExecutionError::Io(error) => match error.kind() {
                Io::NotFound => {
                    let mut fault = Self::missing("path not found");
                    fault.detail("resource", "path");
                    fault
                }
                Io::InvalidInput => Self::invalid("invalid guest operation"),
                Io::PermissionDenied => {
                    Self::new(StatusCode::FORBIDDEN, "forbidden", "guest access denied")
                }
                Io::DirectoryNotEmpty | Io::AlreadyExists => Self::new(
                    StatusCode::PRECONDITION_FAILED,
                    "failed_precondition",
                    "guest path cannot be changed",
                ),
                _ => Self::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "guest operation failed",
                ),
            },
            ExecutionError::NoContainer => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "capacity_unavailable",
                "no mock container available",
            ),
            ExecutionError::GuestPath | ExecutionError::DockerTarget | ExecutionError::Signal => {
                Self::invalid(error.to_string())
            }
            ExecutionError::NotRunning => Self::missing("process not found"),
            ExecutionError::StartTimeout => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "mock process start timed out",
            ),
            ExecutionError::FileOperation => Self::new(
                StatusCode::PRECONDITION_FAILED,
                "failed_precondition",
                "guest file operation failed",
            ),
        }
    }

    pub fn data_response(self) -> Response {
        (self.status, Json(json!({ "error": self.error }))).into_response()
    }
}

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        let mut error = serde_json::to_value(self.error).expect("error envelope serializes");
        error["request_id"] = Value::Null;
        if error.get("details").is_none() {
            error["details"] = json!([]);
        }
        (self.status, Json(error)).into_response()
    }
}

pub(crate) fn fingerprint(target: &str, body: &impl Serialize) -> Fingerprint {
    let mut hash = Sha256::new();
    hash.update(target.as_bytes());
    hash.update([0]);
    hash.update(serde_json::to_vec(body).expect("native request serializes"));
    hash.finalize().into()
}

pub(crate) fn idempotency_key(
    headers: &HeaderMap,
    action: &'static str,
) -> Result<MutationKey, Fault> {
    let key = headers
        .get("idempotency-key")
        .ok_or_else(|| Fault::invalid("missing Idempotency-Key"))?;
    let raw = key.as_bytes();
    if raw.is_empty()
        || raw.len() > 1024
        || !raw
            .iter()
            .all(|&b| b == b'\t' || (b' '..=b'~').contains(&b))
    {
        return Err(Fault::invalid("invalid Idempotency-Key"));
    }
    Ok((action, std::str::from_utf8(raw).expect("ASCII").to_owned()))
}

pub(crate) fn bearer_matches(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer")
                && bool::from(token.as_bytes().ct_eq(expected.as_bytes()))
        })
}

pub(crate) fn public_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7())
}

pub(crate) fn page<T>(
    records: impl IntoIterator<Item = (String, T)>,
    query: &PageQuery,
) -> Result<Page<T>, Fault> {
    let cursor = query
        .cursor
        .as_ref()
        .map(|cursor| {
            let bytes = URL_SAFE_NO_PAD
                .decode(cursor)
                .map_err(|_| Fault::invalid("invalid cursor"))?;
            String::from_utf8(bytes).map_err(|_| Fault::invalid("invalid cursor"))
        })
        .transpose()?;
    let limit = query
        .limit
        .filter(|&limit| limit > 0)
        .unwrap_or(100)
        .min(1000) as usize;
    let mut entries = records
        .into_iter()
        .filter(|(id, _)| cursor.as_ref().is_none_or(|cursor| id > cursor))
        .take(limit + 1)
        .collect::<Vec<_>>();
    let next_cursor = (entries.len() > limit).then(|| {
        entries.pop();
        URL_SAFE_NO_PAD.encode(&entries.last().expect("nonempty page").0)
    });
    Ok(Page {
        data: entries.into_iter().map(|(_, record)| record).collect(),
        next_cursor,
    })
}

pub(crate) fn expires_at(now: Timestamp, ttl: Duration) -> Timestamp {
    now.saturating_add(ttl).unwrap_or(Timestamp::MAX)
}
