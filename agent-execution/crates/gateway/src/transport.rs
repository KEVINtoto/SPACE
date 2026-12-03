use std::time::Duration;

use agent_sandbox_protocol::guest::{
    AuthState, BRIDGE_INLINE_BYTES, BRIDGE_MAX_BYTES, BRIDGE_REQUEST_DIR, BridgeFile,
    BridgeFileKind, BridgeReply, BrowserPolicy, GUEST_TOKEN_FILE, GUEST_TOKEN_HEADER,
    bridge_file_id,
};
use agent_space_client::{
    Error as SpaceError, PORT_RENEWAL_MARGIN, SpaceClient,
    models::{
        CreateCommandRequest, FileReadRequest, FileRemoveRequest, FileType, FileWriteRequest,
        Session,
    },
    sse::CommandReadOptions,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::TryStreamExt;
use http::{HeaderValue, Method, Request, StatusCode, header};
use jiff::Timestamp;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use uuid::Uuid;

use crate::{Gateway, GatewayError, GuestTransportMode, SandboxRole};

const AGENT_UI: &str = "agentui";
const BRIDGE_BINARY: &str = "/usr/local/bin/agent-guest-ctl";
const BRIDGE_ADMIN_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Default)]
pub(crate) struct GuestWorkspace {
    sandbox: String,
    token: Option<String>,
    browser_port: Option<Session>,
    computer_port: Option<Session>,
    pub next_computer_action: Option<Instant>,
}

#[derive(Clone)]
enum Channel {
    Port(Box<Session>),
    Bridge,
}

enum Health {
    Ready,
    Starting,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuestService {
    Browser,
    Computer,
}

impl GuestService {
    fn name(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Computer => "computer",
        }
    }

    fn port(self) -> u16 {
        match self {
            Self::Browser => 891,
            Self::Computer => 892,
        }
    }

    fn starting(self) -> &'static str {
        match self {
            Self::Browser => "BROWSER_NOT_READY",
            Self::Computer => "COMPUTER_NOT_READY",
        }
    }
}

#[derive(Clone)]
pub(crate) struct GuestConnection {
    pub service: GuestService,
    space: SpaceClient,
    pub sandbox: String,
    channel: Channel,
    token: Option<String>,
    pub auth: AuthState,
}

#[derive(Clone, Copy)]
pub(crate) enum GuestOperation {
    Health,
    Verify,
    SetPolicy,
    Action(Uuid),
    Cancel(Uuid),
}

impl GuestOperation {
    fn route(self, service: GuestService) -> (Method, String) {
        match self {
            Self::Health => (Method::GET, "/healthz".to_owned()),
            Self::Verify => (Method::GET, "/v1/auth/verify".to_owned()),
            Self::SetPolicy => (Method::PUT, "/v1/policy".to_owned()),
            Self::Action(_) => (Method::POST, format!("/v1/{}/action", service.name())),
            Self::Cancel(id) => (Method::POST, format!("/v1/actions/{id}:cancel")),
        }
    }

    fn bridge_op(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Verify => "verify-auth",
            Self::SetPolicy => "set-policy",
            Self::Action(_) => "action",
            Self::Cancel(_) => "cancel",
        }
    }

    fn spool(self, body: &[u8]) -> Option<String> {
        if body.is_empty() {
            return None;
        }
        let id = match self {
            Self::Action(id) => id,
            _ => Uuid::now_v7(),
        };
        Some(format!("{BRIDGE_REQUEST_DIR}/req_{id}.json"))
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum GuestTransportError {
    #[error(transparent)]
    Space(#[from] SpaceError),
    #[error("invalid guest response")]
    InvalidResponse,
    #[error("guest command bridge failed")]
    Bridge,
}

impl Gateway {
    pub(crate) async fn prepare_browser(
        &self,
        sandbox: &str,
        role: SandboxRole,
        workspace: &mut GuestWorkspace,
    ) -> Result<GuestConnection, GatewayError> {
        let deadline = Instant::now() + self.0.config.operation_timeout;
        let egress = match role {
            SandboxRole::Unified => self
                .0
                .config
                .policy
                .ui_egress
                .as_ref()
                .unwrap_or(&self.0.config.policy.egress),
            _ => self.0.config.policy.egress_for(role),
        };
        let egress = serde_json::to_value(&egress.egress).map_err(|_| GatewayError::Internal)?;
        let version = hex::encode(Sha256::digest(
            serde_json::to_vec(&egress).map_err(|_| GatewayError::Internal)?,
        ));
        timeout_at(deadline, async {
            let mut connection = self
                .prepare_guest(sandbox, GuestService::Browser, workspace)
                .await?;
            let mut auth = connection.auth.clone();
            if auth.policy_version.as_deref() != Some(&version) {
                let body = serde_json::to_vec(&BrowserPolicy {
                    version: version.clone(),
                    egress,
                })
                .map_err(|_| GatewayError::Internal)?;
                let reply = connection
                    .call(GuestOperation::SetPolicy, body, BRIDGE_ADMIN_TIMEOUT)
                    .await
                    .map_err(|_| GatewayError::Unavailable)?;
                if reply.status_code != StatusCode::OK.as_u16() {
                    return Err(GatewayError::Unavailable);
                }
                auth = connection
                    .verify()
                    .await?
                    .ok_or(GatewayError::Unavailable)?;
                if auth.policy_version.as_deref() != Some(&version) {
                    return Err(GatewayError::Unavailable);
                }
            }
            connection.auth = auth;
            Ok(connection)
        })
        .await
        .map_err(|_| GatewayError::Unavailable)?
    }

    pub(crate) async fn prepare_guest(
        &self,
        sandbox: &str,
        service: GuestService,
        workspace: &mut GuestWorkspace,
    ) -> Result<GuestConnection, GatewayError> {
        if workspace.sandbox != sandbox {
            *workspace = GuestWorkspace {
                sandbox: sandbox.to_owned(),
                ..Default::default()
            };
        }
        let port = match service {
            GuestService::Browser => &mut workspace.browser_port,
            GuestService::Computer => &mut workspace.computer_port,
        };
        let deadline = Instant::now() + self.0.config.operation_timeout;
        let channel = timeout_at(deadline, self.guest_channel(sandbox, service, port))
            .await
            .map_err(|_| GatewayError::Unavailable)??;
        timeout_at(deadline, async {
            let mut connection = GuestConnection {
                service,
                space: self.0.space.clone(),
                sandbox: sandbox.to_owned(),
                channel,
                token: workspace.token.clone(),
                auth: AuthState {
                    ok: false,
                    policy_version: None,
                    boot_id: Uuid::nil(),
                },
            };
            let mut auth = if connection.token.is_some() {
                connection.verify().await?
            } else {
                None
            };
            if auth.is_none() {
                let mut bytes = [0u8; 32];
                getrandom::fill(&mut bytes).map_err(|_| GatewayError::Internal)?;
                let token = hex::encode(bytes);
                connection
                    .write_guest_file(GUEST_TOKEN_FILE, token.as_bytes(), AGENT_UI, false)
                    .await?;
                connection.token = Some(token);
                auth = connection.verify().await?;
                workspace.token.clone_from(&connection.token);
            }
            connection.auth = auth.ok_or(GatewayError::Unavailable)?;
            Ok(connection)
        })
        .await
        .map_err(|_| GatewayError::Unavailable)?
    }

    async fn guest_channel(
        &self,
        sandbox: &str,
        service: GuestService,
        port: &mut Option<Session>,
    ) -> Result<Channel, GatewayError> {
        let mode = self.0.config.guest_transport;
        if mode != GuestTransportMode::CommandBridgeOnly {
            let mut current = port.take();
            for _ in 0..2 {
                let lease = self
                    .0
                    .space
                    .prepare_port_session(
                        sandbox,
                        service.port(),
                        current.as_ref(),
                        &format!("agent-port:{}", Uuid::now_v7()),
                    )
                    .await;
                let session = match lease {
                    Ok(session) => session,
                    Err(error) if mode == GuestTransportMode::Auto && port_unavailable(&error) => {
                        break;
                    }
                    Err(error) => return Err(error.into()),
                };
                let channel = Channel::Port(Box::new(session.clone()));
                let mut health = self.guest_health(sandbox, service, &channel).await;
                loop {
                    match health {
                        Health::Ready => {
                            *port = Some(session);
                            return Ok(channel);
                        }
                        Health::Starting => {
                            sleep(Duration::from_millis(250)).await;
                            health = self.guest_health(sandbox, service, &channel).await;
                        }
                        Health::Unavailable => break,
                    }
                }
                // A cached data-plane route may be stale after wake.
                if current.take().is_none() {
                    break;
                }
            }
            if mode == GuestTransportMode::PortSessionOnly {
                return self.wait_guest_health(sandbox, service, port).await;
            }
        }
        let bridge = Channel::Bridge;
        while !matches!(
            self.guest_health(sandbox, service, &bridge).await,
            Health::Ready
        ) {
            sleep(Duration::from_millis(250)).await;
        }
        Ok(bridge)
    }

    async fn wait_guest_health(
        &self,
        sandbox: &str,
        service: GuestService,
        port: &mut Option<Session>,
    ) -> Result<Channel, GatewayError> {
        let session = self
            .0
            .space
            .prepare_port_session(
                sandbox,
                service.port(),
                None,
                &format!("agent-port:{}", Uuid::now_v7()),
            )
            .await?;
        let channel = Channel::Port(Box::new(session.clone()));
        while !matches!(
            self.guest_health(sandbox, service, &channel).await,
            Health::Ready
        ) {
            sleep(Duration::from_millis(250)).await;
        }
        *port = Some(session);
        Ok(channel)
    }

    async fn guest_health(
        &self,
        sandbox: &str,
        service: GuestService,
        channel: &Channel,
    ) -> Health {
        let connection = GuestConnection {
            service,
            space: self.0.space.clone(),
            sandbox: sandbox.to_owned(),
            channel: channel.clone(),
            token: None,
            auth: AuthState {
                ok: false,
                policy_version: None,
                boot_id: Uuid::nil(),
            },
        };
        match timeout(
            self.0.config.process_control_timeout,
            connection.call(GuestOperation::Health, Vec::new(), BRIDGE_ADMIN_TIMEOUT),
        )
        .await
        {
            Ok(Ok(reply))
                if reply.status_code == StatusCode::OK.as_u16() && reply.body["ok"] == true =>
            {
                Health::Ready
            }
            Ok(Ok(reply))
                if reply.status_code == StatusCode::SERVICE_UNAVAILABLE.as_u16()
                    && reply.body["code"] == service.starting() =>
            {
                Health::Starting
            }
            _ => Health::Unavailable,
        }
    }
}

fn port_unavailable(error: &SpaceError) -> bool {
    error.http_failure().is_some_and(|failure| {
        matches!(
            failure.status,
            StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::NOT_IMPLEMENTED
                | StatusCode::SERVICE_UNAVAILABLE
        )
    })
}

impl GuestConnection {
    async fn verify(&self) -> Result<Option<AuthState>, GatewayError> {
        let reply = match self
            .call(GuestOperation::Verify, Vec::new(), BRIDGE_ADMIN_TIMEOUT)
            .await
        {
            Ok(reply) => reply,
            // The CLI cannot call the server until the on-disk token exists.
            Err(GuestTransportError::Bridge) if matches!(self.channel, Channel::Bridge) => {
                return Ok(None);
            }
            Err(_) => return Err(GatewayError::Unavailable),
        };
        if reply.status_code == StatusCode::UNAUTHORIZED.as_u16()
            || (reply.status_code == StatusCode::SERVICE_UNAVAILABLE.as_u16()
                && reply.body["code"] == "TOKEN_NOT_PROVISIONED")
        {
            return Ok(None);
        }
        if reply.status_code != StatusCode::OK.as_u16() {
            return Err(GatewayError::Unavailable);
        }
        let state: AuthState =
            serde_json::from_value(reply.body).map_err(|_| GatewayError::Unavailable)?;
        if !state.ok || state.boot_id.is_nil() {
            return Err(GatewayError::Unavailable);
        }
        Ok(Some(state))
    }

    pub async fn renew(&self) -> Result<Self, GuestTransportError> {
        let Channel::Port(current) = &self.channel else {
            return Ok(self.clone());
        };
        if !current.needs_renewal_at(
            Timestamp::now(),
            PORT_RENEWAL_MARGIN + Duration::from_secs(2),
        ) {
            return Ok(self.clone());
        }
        let session = self
            .space
            .prepare_port_session(
                &self.sandbox,
                self.service.port(),
                None,
                &format!("agent-port:{}", Uuid::now_v7()),
            )
            .await?;
        Ok(Self {
            channel: Channel::Port(Box::new(session)),
            ..self.clone()
        })
    }

    pub async fn call(
        &self,
        operation: GuestOperation,
        body: Vec<u8>,
        allowance: Duration,
    ) -> Result<BridgeReply, GuestTransportError> {
        match &self.channel {
            Channel::Port(session) => self.proxy(session, operation, body).await,
            Channel::Bridge => self.bridge(operation, body, allowance).await,
        }
    }

    async fn proxy(
        &self,
        session: &Session,
        operation: GuestOperation,
        body: Vec<u8>,
    ) -> Result<BridgeReply, GuestTransportError> {
        let (method, path) = operation.route(self.service);
        let mut request = Request::builder().method(method).uri(path);
        if !matches!(operation, GuestOperation::Health) {
            let token = self
                .token
                .as_deref()
                .ok_or(GuestTransportError::InvalidResponse)?;
            let mut value =
                HeaderValue::from_str(token).map_err(|_| GuestTransportError::InvalidResponse)?;
            value.set_sensitive(true);
            request = request.header(GUEST_TOKEN_HEADER, value);
        }
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(body)
            .map_err(|_| GuestTransportError::InvalidResponse)?;
        let mut reply = self.space.proxy_request(session, request).await?;
        let status_code = reply.status().as_u16();
        let mut data = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(SpaceError::from)? {
            if chunk.len() > BRIDGE_MAX_BYTES - data.len() {
                return Err(GuestTransportError::InvalidResponse);
            }
            data.extend_from_slice(&chunk);
        }
        let body = serde_json::from_slice(&data).unwrap_or(Value::Null);
        Ok(BridgeReply { status_code, body })
    }

    async fn bridge(
        &self,
        operation: GuestOperation,
        body: Vec<u8>,
        allowance: Duration,
    ) -> Result<BridgeReply, GuestTransportError> {
        let spool = operation.spool(&body);
        let result = self
            .run_bridge(operation, spool.as_deref(), &body, allowance)
            .await;
        if let Some(path) = spool {
            let _ = timeout(
                Duration::from_secs(2),
                self.remove_guest_file(&path, AGENT_UI),
            )
            .await;
        }
        result
    }

    async fn run_bridge(
        &self,
        operation: GuestOperation,
        spool: Option<&str>,
        body: &[u8],
        allowance: Duration,
    ) -> Result<BridgeReply, GuestTransportError> {
        let mut argv = vec![
            BRIDGE_BINARY.to_owned(),
            "--service".to_owned(),
            self.service.name().to_owned(),
            "--op".to_owned(),
            operation.bridge_op().to_owned(),
        ];
        if let Some(path) = spool {
            self.write_guest_file(path, body, AGENT_UI, true).await?;
            argv.extend([
                "--request-file".to_owned(),
                path.to_owned(),
                "--unlink-request".to_owned(),
            ]);
        }
        if let GuestOperation::Cancel(id) = operation {
            argv.extend(["--action-id".to_owned(), id.to_string()]);
        }
        let key = format!("agent-bridge:{}", Uuid::now_v7());
        let max_time = allowance + Duration::from_secs(4);
        let command = self
            .space
            .create_command(
                &self.sandbox,
                &CreateCommandRequest {
                    command: argv,
                    user: Some(AGENT_UI.to_owned()),
                    cwd: Some("/run/agentui".to_owned()),
                    stdin: Some(false),
                    timeout: Some(format!("{}s", max_time.as_secs().max(1))),
                    ..Default::default()
                },
                &key,
            )
            .await?;
        if command.sandbox_id != self.sandbox {
            return Err(GuestTransportError::InvalidResponse);
        }
        let output = self
            .space
            .collect_command_output(
                &command,
                CommandReadOptions {
                    deadline: max_time,
                    idle_timeout: max_time,
                    max_output_bytes: BRIDGE_INLINE_BYTES + 1024,
                    ..Default::default()
                },
            )
            .await?;
        if output.exit_code != 0 || !output.output_complete {
            return Err(GuestTransportError::Bridge);
        }
        if let Ok(reply) = serde_json::from_slice::<BridgeReply>(&output.stdout) {
            if output.stdout.len() <= BRIDGE_INLINE_BYTES + 1 {
                return Ok(reply);
            }
            return Err(GuestTransportError::InvalidResponse);
        }
        let file: BridgeFile = serde_json::from_slice(&output.stdout)
            .map_err(|_| GuestTransportError::InvalidResponse)?;
        if bridge_file_id(&file.response_file, BridgeFileKind::Response).is_none() {
            return Err(GuestTransportError::InvalidResponse);
        }
        let result = self.read_bridge_file(&file).await;
        let _ = timeout(
            Duration::from_secs(2),
            self.remove_guest_file(&file.response_file, AGENT_UI),
        )
        .await;
        result
    }

    async fn read_bridge_file(
        &self,
        file: &BridgeFile,
    ) -> Result<BridgeReply, GuestTransportError> {
        if !(BRIDGE_INLINE_BYTES + 1..=BRIDGE_MAX_BYTES).contains(&file.size_bytes) {
            return Err(GuestTransportError::InvalidResponse);
        }
        let bytes = self
            .read_guest_file(&file.response_file, AGENT_UI, file.size_bytes)
            .await?;
        if bytes.len() != file.size_bytes || hex::encode(Sha256::digest(&bytes)) != file.sha256 {
            return Err(GuestTransportError::InvalidResponse);
        }
        serde_json::from_slice(&bytes).map_err(|_| GuestTransportError::InvalidResponse)
    }

    pub async fn read_guest_file(
        &self,
        path: &str,
        user: &str,
        max: usize,
    ) -> Result<Vec<u8>, GuestTransportError> {
        use agent_space_client::models::FileStatRequest;
        let info = self
            .space
            .stat_file(
                &self.sandbox,
                &FileStatRequest {
                    path: path.to_owned(),
                    user: Some(user.to_owned()),
                },
            )
            .await?
            .entry;
        if info.file_type != FileType::File || info.size_bytes > max as u64 {
            return Err(GuestTransportError::InvalidResponse);
        }
        let mut stream = std::pin::pin!(
            self.space
                .read_file(
                    &self.sandbox,
                    &FileReadRequest {
                        path: path.to_owned(),
                        offset: 0,
                        length: info.size_bytes.max(1),
                        user: Some(user.to_owned()),
                    }
                )
                .await?
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.try_next().await? {
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() as u64 != info.size_bytes {
            return Err(GuestTransportError::InvalidResponse);
        }
        Ok(bytes)
    }

    pub async fn write_guest_file(
        &self,
        path: &str,
        data: &[u8],
        user: &str,
        parents: bool,
    ) -> Result<(), SpaceError> {
        let reply = self
            .space
            .write_file(
                &self.sandbox,
                &FileWriteRequest {
                    path: path.to_owned(),
                    data_base64: STANDARD.encode(data),
                    append: false,
                    user: Some(user.to_owned()),
                    parents,
                },
                &format!("agent-write:{}", Uuid::now_v7()),
            )
            .await?;
        if reply.bytes_written != data.len() as u64 {
            return Err(SpaceError::Protocol("incomplete guest file write"));
        }
        Ok(())
    }

    pub async fn remove_guest_file(&self, path: &str, user: &str) -> Result<(), SpaceError> {
        self.space
            .remove_file(
                &self.sandbox,
                &FileRemoveRequest {
                    path: path.to_owned(),
                    recursive: false,
                    user: Some(user.to_owned()),
                },
                &format!("agent-remove:{}", Uuid::now_v7()),
            )
            .await?;
        Ok(())
    }

    pub async fn clean_action_spool(&self, id: Uuid) {
        if matches!(self.channel, Channel::Bridge) {
            let path = format!("{BRIDGE_REQUEST_DIR}/req_{id}.json");
            let _ = timeout(
                Duration::from_secs(2),
                self.remove_guest_file(&path, AGENT_UI),
            )
            .await;
        }
    }
}
