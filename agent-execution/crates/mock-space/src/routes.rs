use std::{collections::BTreeMap, time::Duration};

use agent_space_client::{models::*, network_policy::NetworkPolicyV1};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use http::{HeaderMap, StatusCode, header};
use jiff::Timestamp;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{
    MockSpace,
    executor::{
        command_timeout,
        files::{FileAction, FileOutput},
    },
    state::{
        CommandRuntime, Effect, Fault, SandboxEntry, SessionEntry, attachment, expires_at,
        fingerprint, idempotency_key, page, public_id,
    },
};

mod data;

pub use data::data_plane;

pub fn router(mock: MockSpace) -> Router {
    control_plane(mock.clone()).merge(data_plane(mock))
}

pub fn control_plane(mock: MockSpace) -> Router {
    Router::new()
        .route("/v1/sandboxes", get(list_sandboxes).post(create_sandbox))
        .route(
            "/v1/sandboxes/{id}",
            get(get_sandbox)
                .patch(update_sandbox)
                .delete(delete_sandbox)
                .post(sandbox_action),
        )
        .route("/v1/sandboxes/{id}/stats", get(stats))
        .route("/v1/sandboxes/{id}/network-policy", get(network_policy))
        .route("/v1/operations/{id}", get(get_operation))
        .route("/v1/sandboxes/{id}/commands", post(create_command))
        .route("/v1/sandboxes/{id}/processes", get(list_processes))
        .route(
            "/v1/sandboxes/{id}/processes/{process}",
            get(get_process).post(process_action),
        )
        .route(
            "/v1/sandboxes/{id}/port-sessions",
            post(create_port_session),
        )
        .route(
            "/v1/sandboxes/{id}/sessions/{session}",
            delete(revoke_session),
        )
        .route(
            "/v1/sandboxes/{id}/{resource}",
            post(files).layer(DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route_layer(middleware::from_fn_with_state(
            mock.clone(),
            management_auth,
        ))
        .with_state(mock)
}

async fn management_auth(State(mock): State<MockSpace>, request: Request, next: Next) -> Response {
    if !mock.authenticated(request.headers()) {
        return Fault::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "valid management bearer token required",
        )
        .into_response();
    }
    next.run(request).await
}

struct ApiJson<T>(T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Fault;

    async fn from_request(request: Request, state: &S) -> Result<Self, Fault> {
        let Json(body) = Json::<T>::from_request(request, state)
            .await
            .map_err(|error| {
                Fault::new(error.status(), "invalid_request", "invalid JSON request")
            })?;
        Ok(Self(body))
    }
}

type Accepted = (StatusCode, Json<SandboxOperationResponse>);

async fn create_sandbox(
    State(mock): State<MockSpace>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreateSandboxRequest>,
) -> Result<Accepted, Fault> {
    let key = idempotency_key(&headers, "create_sandbox")?;
    let digest = fingerprint("", &req);
    if req.template.trim().is_empty() {
        return Err(Fault::invalid("template must be provided"));
    }
    tokio::task::spawn_blocking(move || {
        let config = mock.config();
        let mut state = mock.lock();
        if let Some(operation) = state.replay(&key, digest)? {
            return Ok(accepted(state.operation_response(operation)));
        }
        let id = public_id("sbx");
        let effect = if config.fail_create {
            Effect::FailedCreate
        } else {
            let execution = state.backend.allocate().map_err(Fault::execution)?;
            let now = Timestamp::now();
            let sandbox = Sandbox {
                id: id.clone(),
                name: req.name,
                state: SandboxState::Creating,
                failure_code: None,
                conditions: Vec::new(),
                template: Some(req.template),
                template_digest: Some(format!("sha256:{}", "0".repeat(64))),
                resources: req.resources.unwrap_or_default(),
                metadata: req.metadata,
                expires_at: None,
                idle_timeout: req.idle_timeout,
                idle_action: req.idle_action,
                created_at: now,
                updated_at: now,
            };
            state.sandboxes.insert(
                id.clone(),
                SandboxEntry {
                    sandbox,
                    execution,
                    policy: req.network_policy,
                    env: req.env,
                    ports: BTreeMap::new(),
                    cancel: mock.sandbox_token(),
                    files: Default::default(),
                },
            );
            Effect::Create
        };
        let response = state.accept(id, "create_sandbox", effect, config.operation_delay);
        state
            .idempotency
            .insert(key, (digest, response.operation_id.clone()));
        Ok(accepted(response))
    })
    .await
    .map_err(|_| {
        Fault::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "sandbox allocation did not finish",
        )
    })?
}

async fn list_sandboxes(
    State(mock): State<MockSpace>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page<Sandbox>>, Fault> {
    let state = mock.lock();
    page(
        state
            .sandboxes
            .iter()
            .map(|(id, entry)| (id.clone(), entry.sandbox.clone())),
        &query,
    )
    .map(Json)
}

async fn get_sandbox(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
) -> Result<Json<Sandbox>, Fault> {
    Ok(Json(mock.lock().sandbox(&id)?.sandbox.clone()))
}

async fn get_operation(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
) -> Result<Json<OperationRecord>, Fault> {
    mock.lock()
        .operations
        .get(&id)
        .cloned()
        .map(Json)
        .ok_or_else(|| Fault::missing("operation not found"))
}

async fn stats(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
) -> Result<Json<SandboxStats>, Fault> {
    let memory_mib = mock
        .lock()
        .running(&id)?
        .sandbox
        .resources
        .memory_mib
        .unwrap_or(512);
    Ok(Json(SandboxStats {
        sandbox_id: id,
        cpu_max: "max 100000".to_owned(),
        memory_max: u64::from(memory_mib) * 1024 * 1024,
        memory_current: 0,
        pids_max: 512,
        pids_current: 0,
        cpu_usage_usec: 0,
        network_tx_bytes: 0,
        network_rx_bytes: 0,
        net_gateway_reachable: true,
        tcp_active_connections: 0,
        tcp_total_connections: 0,
        tcp_denied_connections: 0,
        udp_active_mappings: 0,
        bytes_forwarded: 0,
    }))
}

async fn network_policy(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
) -> Result<Response, Fault> {
    let policy = mock
        .lock()
        .sandbox(&id)?
        .policy
        .clone()
        .ok_or_else(|| Fault::missing("sandbox has no network policy"))?;
    let revision = format!("\"{}\"", hex::encode(fingerprint(&id, &policy)));
    Ok(([(header::ETAG, revision)], Json::<NetworkPolicyV1>(policy)).into_response())
}

async fn update_sandbox(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<UpdateSandboxRequest>,
) -> Result<Accepted, Fault> {
    if req.resources.as_ref().is_some_and(|r| r.disk_mib.is_some()) {
        return Err(Fault::invalid("sandbox disk size cannot be patched"));
    }
    let digest = fingerprint(&id, &req);
    enqueue(
        &mock,
        id,
        &headers,
        "update_sandbox",
        Effect::Patch(req),
        digest,
    )
}

async fn delete_sandbox(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Accepted, Fault> {
    lifecycle(&mock, id, SandboxAction::Delete, &headers)
}

async fn sandbox_action(
    State(mock): State<MockSpace>,
    Path(segment): Path<String>,
    headers: HeaderMap,
) -> Result<Accepted, Fault> {
    let (id, action) = segment
        .rsplit_once(':')
        .ok_or_else(|| Fault::missing("sandbox action not found"))?;
    let action = match action {
        "pause" => SandboxAction::Pause,
        "suspend" => SandboxAction::Suspend,
        "wake" => SandboxAction::Wake,
        "start" => SandboxAction::Start,
        "stop" => SandboxAction::Stop,
        "resume" => SandboxAction::Resume,
        "restore" => SandboxAction::Restore,
        _ => return Err(Fault::missing("sandbox action not found")),
    };
    lifecycle(&mock, id.to_owned(), action, &headers)
}

fn lifecycle(
    mock: &MockSpace,
    id: String,
    action: SandboxAction,
    headers: &HeaderMap,
) -> Result<Accepted, Fault> {
    let kind = match action {
        SandboxAction::Pause => "pause_sandbox",
        SandboxAction::Suspend => "suspend_sandbox",
        SandboxAction::Wake => "wake_sandbox",
        SandboxAction::Start => "start_sandbox",
        SandboxAction::Stop => "stop_sandbox",
        SandboxAction::Resume => "resume_sandbox",
        SandboxAction::Restore => "restore_sandbox",
        SandboxAction::Delete => "delete_sandbox",
        SandboxAction::Unknown => return Err(Fault::missing("sandbox action not found")),
    };
    let digest = fingerprint(&id, &action);
    enqueue(mock, id, headers, kind, Effect::Action(action), digest)
}

fn enqueue(
    mock: &MockSpace,
    id: String,
    headers: &HeaderMap,
    kind: &'static str,
    effect: Effect,
    digest: [u8; 32],
) -> Result<Accepted, Fault> {
    let key = idempotency_key(headers, kind)?;
    let mut state = mock.lock();
    if let Some(operation) = state.replay(&key, digest)? {
        return Ok(accepted(state.operation_response(operation)));
    }
    state.sandbox(&id)?;
    let response = state.accept(id, kind, effect, mock.config().operation_delay);
    state
        .idempotency
        .insert(key, (digest, response.operation_id.clone()));
    Ok(accepted(response))
}

fn accepted(response: SandboxOperationResponse) -> Accepted {
    (StatusCode::ACCEPTED, Json(response))
}

async fn create_command(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreateCommandRequest>,
) -> Result<Response, Fault> {
    req.validate().map_err(|_| Fault::invalid("invalid argv"))?;
    command_timeout(req.timeout.as_deref()).map_err(Fault::execution)?;
    let streaming = data::accepts_events(&headers);
    if streaming && req.pty.is_some() {
        let mut fault = Fault::invalid("SSE cannot start a command with a PTY");
        fault.detail("field", "pty");
        return Err(fault);
    }
    let key = idempotency_key(&headers, "create_command")?;
    let digest = fingerprint(&id, &req);
    let entry = {
        let mut state = mock.lock();
        if let Some(session) = state.replay(&key, digest)? {
            let entry = state
                .sessions
                .get_mut(&session)
                .ok_or_else(|| Fault::missing("session not found"))?;
            entry.refresh(mock.config())?;
            entry.clone()
        } else {
            let sandbox = state.running(&id)?;
            let mut req = req;
            let mut env = sandbox.env.clone();
            env.append(&mut req.env);
            req.env = env;
            let command = CommandRuntime::new(
                req,
                mock.config().retained_frames,
                sandbox.cancel.child_token(),
            );
            let entry = session(&mock, id, Some(command), None)?;
            state
                .idempotency
                .insert(key, (digest, entry.public.id.clone()));
            state
                .sessions
                .insert(entry.public.id.clone(), entry.clone());
            entry
        }
    };
    if streaming {
        return Ok(data::open_events(&mock, entry, None, true)
            .await
            .unwrap_or_else(Fault::data_response));
    }
    Ok((StatusCode::CREATED, Json(entry.handle())).into_response())
}

async fn list_processes(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page<Process>>, Fault> {
    let state = mock.lock();
    state.running(&id)?;
    let running = state.sessions.iter().filter_map(|(sid, session)| {
        if session.public.sandbox_id != id {
            return None;
        }
        let process = session
            .command
            .as_ref()?
            .process(mock.config().exited_process_ttl, false)?;
        Some((sid.clone(), process))
    });
    page(running, &query).map(Json)
}

async fn get_process(
    State(mock): State<MockSpace>,
    Path((id, pid)): Path<(String, String)>,
) -> Result<Json<Process>, Fault> {
    let state = mock.lock();
    state.running(&id)?;
    state
        .sessions
        .get(&pid)
        .filter(|session| session.public.sandbox_id == id)
        .and_then(|session| session.command.as_ref())
        .and_then(|command| command.process(mock.config().exited_process_ttl, true))
        .map(Json)
        .ok_or_else(|| Fault::missing("process not found"))
}

async fn process_action(
    State(mock): State<MockSpace>,
    Path((id, segment)): Path<(String, String)>,
    body: Option<Json<ProcessSignalRequest>>,
) -> Result<Json<MutationResponse>, Fault> {
    let (pid, action) = segment
        .rsplit_once(':')
        .ok_or_else(|| Fault::missing("process action not found"))?;
    let signal = match (action, body) {
        ("kill", _) => 9,
        ("signal", Some(Json(input))) if (1..=64).contains(&input.signal) => input.signal,
        ("signal", _) => {
            return Err(Fault::invalid(
                "signal request requires a number between 1 and 64",
            ));
        }
        _ => return Err(Fault::missing("process action not found")),
    };
    let command = {
        let state = mock.lock();
        state.running(&id)?;
        state
            .sessions
            .get(pid)
            .filter(|session| session.public.sandbox_id == id)
            .and_then(|session| session.command.clone())
            .ok_or_else(|| Fault::missing("process not found"))?
    };
    command.signal(signal).await?;
    Ok(Json(MutationResponse { ok: true }))
}

async fn create_port_session(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreatePortSessionRequest>,
) -> Result<(StatusCode, Json<Session>), Fault> {
    if !mock.config().port_sessions_enabled {
        return Err(Fault::missing("port sessions are disabled"));
    }
    if req.port == 0 {
        return Err(Fault::invalid("port must be between 1 and 65535"));
    }
    let key = idempotency_key(&headers, "create_port_session")?;
    let digest = fingerprint(&id, &req);
    let mut state = mock.lock();
    if let Some(session) = state.replay(&key, digest)? {
        let entry = state
            .sessions
            .get_mut(&session)
            .ok_or_else(|| Fault::missing("session not found"))?;
        entry.refresh(mock.config())?;
        return Ok((StatusCode::CREATED, Json(entry.public())));
    }
    state.running(&id)?;
    let entry = session(&mock, id, None, Some(req))?;
    state
        .idempotency
        .insert(key, (digest, entry.public.id.clone()));
    state
        .sessions
        .insert(entry.public.id.clone(), entry.clone());
    Ok((StatusCode::CREATED, Json(entry.public)))
}

fn session(
    mock: &MockSpace,
    sandbox_id: String,
    command: Option<std::sync::Arc<CommandRuntime>>,
    port: Option<CreatePortSessionRequest>,
) -> Result<SessionEntry, Fault> {
    let (id, kind, scope) = if port.is_some() {
        (public_id("port"), SessionKind::Port, "port:connect")
    } else {
        (public_id("proc"), SessionKind::Process, "process:connect")
    };
    let now = Timestamp::now();
    let attach = attachment(&id, kind, mock.config())?;
    let public = Session {
        id,
        sandbox_id,
        kind,
        state: SessionState::Pending,
        reconnect_count: 0,
        last_reconnect_reason: None,
        scopes: vec![scope.to_owned()],
        target_port: port.map(|port| port.port),
        target_protocol: port.map(|port| {
            match port.protocol {
                PortProtocol::Http => "http",
                PortProtocol::Tcp => "tcp",
            }
            .to_owned()
        }),
        target_path: None,
        attach: Some(attach),
        created_at: now,
        updated_at: now,
        expires_at: Some(expires_at(now, mock.config().session_ttl)),
    };
    Ok(SessionEntry {
        public,
        revoked: mock.sandbox_token(),
        command,
    })
}

async fn revoke_session(
    State(mock): State<MockSpace>,
    Path((id, sid)): Path<(String, String)>,
) -> Result<Json<Session>, Fault> {
    let mut state = mock.lock();
    state.sandbox(&id)?;
    let session = state
        .sessions
        .get_mut(&sid)
        .filter(|session| session.public.sandbox_id == id)
        .ok_or_else(|| Fault::missing("session not found"))?;
    session.revoked.cancel();
    session.public.attach = None;
    session.public.state = SessionState::Revoked;
    session.public.updated_at = Timestamp::now();
    Ok(Json(session.public()))
}

async fn files(
    State(mock): State<MockSpace>,
    Path((id, resource)): Path<(String, String)>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<Value>,
) -> Result<Response, Fault> {
    let (action, mutation, replay) = match resource.as_str() {
        "files:stat" => ("stat", false, false),
        "files:list" => ("list", false, false),
        "files:read" => ("read", false, false),
        "files:write" => ("write", true, true),
        "files:write_batch" => ("write_batch", true, true),
        "files:mkdir" => ("mkdir", true, false),
        "files:remove" => ("remove", true, false),
        "files:rename" => ("rename", true, true),
        _ => return Err(Fault::missing("file action not found")),
    };
    let key = mutation
        .then(|| idempotency_key(&headers, action))
        .transpose()?;
    let digest = replay.then(|| fingerprint(&id, &body));
    let action = FileAction::parse(action, body).map_err(|_| {
        Fault::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "invalid file arguments",
        )
    })?;
    action
        .validate()
        .map_err(|error| Fault::invalid(error.to_string()))?;
    let (execution, ledger) = {
        let state = mock.lock();
        let sandbox = state.running(&id)?;
        (sandbox.execution.clone(), sandbox.files.clone())
    };
    let result = if let (Some(key), Some(digest)) = (key, digest) {
        // Serialize duplicate writes through execution and retain the result
        // even when a batch failed after applying an earlier entry.
        let mut ledger = ledger.lock_owned().await;
        ledger.retain(|_, (_, _, time)| time.elapsed() < Duration::from_secs(60));
        if let Some((old, result, _)) = ledger.get(&key) {
            if *old != digest {
                return Err(Fault::idempotency_conflict());
            }
            result.clone()
        } else {
            let task = tokio::spawn(async move {
                let result = action.execute(execution).await.map_err(Fault::execution);
                ledger.insert(key, (digest, result.clone(), tokio::time::Instant::now()));
                result
            });
            task.await.map_err(|_| {
                Fault::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "file mutation did not finish",
                )
            })?
        }
    } else {
        action.execute(execution).await.map_err(Fault::execution)
    }?;
    Ok(match result {
        FileOutput::Json(value) => Json(value).into_response(),
        FileOutput::Bytes(data) => {
            ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
        }
    })
}
