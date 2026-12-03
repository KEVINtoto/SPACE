use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use agent_mock_space::{MockConfig, MockSpace, router as mock_router};
use agent_sandbox_protocol::{
    BrowserAction, ComputerAction, FrameToken, RunCodeInput, ToolCallResponse, ToolCallStatus,
    ToolError, ToolErrorCode, ToolUsage,
    guest::{
        ActionOutcome, ActionReceipt, AuthState, BRIDGE_INLINE_BYTES, BRIDGE_RESPONSE_DIR,
        BridgeFile, BridgeFileKind, BridgeReply, BrowserActionRequest, BrowserActionResponse,
        BrowserArtifact, BrowserPolicy, ComputerActionRequest, ComputerActionResponse,
        ComputerFrame, ComputerResult, GUEST_TOKEN_FILE, GUEST_TOKEN_HEADER, bridge_file_id,
    },
    policy::BusyPolicy,
};
use agent_space_client::{SpaceClient, SpaceConfig};
use agent_tool_gateway::{Gateway, GatewayConfig, GuestTransportMode, HttpAuth, http_router};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use http::{Method, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, SqliteConnection, migrate::Migrator, sqlite::SqliteConnectOptions};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Semaphore, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SPACE_KEY: &str = "synthetic-phase4-space";
const GATEWAY_KEY: &str = "synthetic-phase4-gateway";
const ORIGIN: &str = "http://localhost:8787";
const PAGE_URL: &str = "https://example.test/private-fixture-path?fixture-query=secret";
const AX_TEXT: &str = "synthetic-private-accessibility-text";
const LIMIT: Duration = Duration::from_secs(10);

macro_rules! sql {
    ($statement:literal) => {
        concat!("/*", module_path!(), ":", line!(), "*/ ", $statement)
    };
}

struct HttpServer {
    base: String,
    task: JoinHandle<()>,
}

impl HttpServer {
    async fn start(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            base: format!("http://{address}"),
            task,
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct CancelBarrier {
    running: Semaphore,
    requested: Semaphore,
    confirm: Semaphore,
    released: CancellationToken,
}

impl Default for CancelBarrier {
    fn default() -> Self {
        Self {
            running: Semaphore::new(0),
            requested: Semaphore::new(0),
            confirm: Semaphore::new(0),
            released: CancellationToken::new(),
        }
    }
}

async fn take(signal: &Semaphore) {
    timeout(LIMIT, signal.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
}

#[derive(Default)]
struct GuestState {
    files: HashMap<String, Vec<u8>>,
    policy: Option<String>,
    operations: Vec<(String, String)>,
    active_action: Option<Uuid>,
    click_writes: usize,
    screenshots: usize,
    spill_fault: Option<SpillFault>,
    cancel_boot: Option<Uuid>,
    cleaned_responses: usize,
    port_requests: usize,
    observed_ports: Vec<u64>,
    computer_calls: usize,
    bridge_cancels: Vec<String>,
}

#[derive(Clone, Copy)]
enum SpillFault {
    Hash,
    Size,
}

#[derive(Clone)]
struct Guest {
    state: Arc<Mutex<GuestState>>,
    barrier: Arc<CancelBarrier>,
    boot: Uuid,
}

impl Guest {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(GuestState::default())),
            barrier: Arc::new(CancelBarrier::default()),
            boot: Uuid::now_v7(),
        }
    }

    async fn operation(
        &self,
        source: &str,
        method: &Method,
        path: &str,
        token: Option<&[u8]>,
        body: Value,
    ) -> BridgeReply {
        let reply = |status: StatusCode, body| BridgeReply {
            status_code: status.as_u16(),
            body,
        };
        self.state
            .lock()
            .unwrap()
            .operations
            .push((source.to_owned(), path.to_owned()));
        if path == "/healthz" {
            assert_eq!(*method, Method::GET);
            assert!(token.is_none());
            return reply(StatusCode::OK, json!({"ok": true}));
        }
        {
            let state = self.state.lock().unwrap();
            assert_eq!(state.files.get(GUEST_TOKEN_FILE).map(Vec::as_slice), token);
            assert!(token.is_some_and(|bytes| bytes.len() == 64));
        }
        match path {
            "/v1/auth/verify" => {
                assert_eq!(*method, Method::GET);
                let auth = AuthState {
                    ok: true,
                    policy_version: self.state.lock().unwrap().policy.clone(),
                    boot_id: self.boot,
                };
                reply(StatusCode::OK, serde_json::to_value(auth).unwrap())
            }
            "/v1/policy" => {
                assert_eq!(*method, Method::PUT);
                let policy: BrowserPolicy = serde_json::from_value(body).unwrap();
                self.state.lock().unwrap().policy = Some(policy.version);
                reply(StatusCode::OK, json!({"ok":true}))
            }
            "/v1/browser/action" => {
                assert_eq!(*method, Method::POST);
                let action: BrowserActionRequest = serde_json::from_value(body).unwrap();
                assert_eq!(action.boot_id, self.boot);
                assert_eq!(
                    Some(action.policy_version.as_str()),
                    self.state.lock().unwrap().policy.as_deref()
                );
                let id = action.action_id;
                match self.browser_action(action).await {
                    Ok(outcome) => reply(
                        StatusCode::OK,
                        serde_json::to_value(ActionReceipt {
                            action_id: id,
                            boot_id: self.boot,
                            outcome,
                        })
                        .unwrap(),
                    ),
                    Err(reply) => reply,
                }
            }
            "/v1/computer/action" => {
                let action: ComputerActionRequest = serde_json::from_value(body).unwrap();
                assert_eq!(action.boot_id, self.boot);
                assert!(*method == Method::POST && self.state.lock().unwrap().policy.is_some());
                self.state.lock().unwrap().computer_calls += 1;
                let frame_id = FrameToken {
                    boot_epoch: 192,
                    seq: 2,
                };
                let (status, outcome) = match action.action {
                    ComputerAction::Observe => (
                        StatusCode::OK,
                        ActionOutcome::Succeeded {
                            response: ComputerActionResponse {
                                result: ComputerResult {
                                    frame_id: Some(frame_id),
                                    ..Default::default()
                                },
                                frames: vec![ComputerFrame {
                                    frame_id,
                                    width: 1,
                                    height: 1,
                                    active_window: None,
                                    data_base64: STANDARD.encode(png()),
                                }],
                            },
                        },
                    ),
                    ComputerAction::Click { .. } => {
                        assert_eq!(action.expected_frame_id.map(|id| id.boot_epoch), Some(99));
                        (
                            StatusCode::CONFLICT,
                            ActionOutcome::Failed {
                                error: ToolError {
                                    code: ToolErrorCode::StaleFrame,
                                    message: "fixture baseline changed".into(),
                                    retryable: true,
                                    details: json!({"reason": "generation_mismatch", "current_frame_id": frame_id}),
                                },
                            },
                        )
                    }
                    ComputerAction::Wait { .. } => {
                        self.state.lock().unwrap().active_action = Some(action.action_id);
                        self.barrier.running.add_permits(1);
                        self.barrier.released.cancelled().await;
                        (
                            StatusCode::CONFLICT,
                            ActionOutcome::Failed {
                                error: cancelled_error(),
                            },
                        )
                    }
                    other => panic!("unexpected computer action {other:?}"),
                };
                reply(
                    status,
                    serde_json::to_value(ActionReceipt {
                        action_id: action.action_id,
                        boot_id: self.boot,
                        outcome,
                    })
                    .unwrap(),
                )
            }
            _ => {
                assert_eq!(*method, Method::POST);
                let id = path
                    .strip_prefix("/v1/actions/")
                    .unwrap()
                    .strip_suffix(":cancel")
                    .unwrap()
                    .parse()
                    .unwrap();
                let (active, boot_id) = {
                    let state = self.state.lock().unwrap();
                    (
                        state.active_action == Some(id),
                        state.cancel_boot.unwrap_or(self.boot),
                    )
                };
                let outcome: ActionOutcome = if active {
                    self.barrier.requested.add_permits(1);
                    take(&self.barrier.confirm).await;
                    self.state.lock().unwrap().active_action = None;
                    self.barrier.released.cancel();
                    ActionOutcome::Failed {
                        error: cancelled_error(),
                    }
                } else {
                    ActionOutcome::NotFound
                };
                reply(
                    StatusCode::OK,
                    serde_json::to_value(ActionReceipt {
                        action_id: id,
                        boot_id,
                        outcome,
                    })
                    .unwrap(),
                )
            }
        }
    }

    async fn browser_action(
        &self,
        action: BrowserActionRequest,
    ) -> Result<ActionOutcome, BridgeReply> {
        let mut artifacts = Vec::new();
        let result = match action.action {
            BrowserAction::CreateContext { .. } => json!({"url":"about:blank"}),
            BrowserAction::Screenshot { .. } => {
                self.state.lock().unwrap().screenshots += 1;
                artifacts.push(BrowserArtifact::Screenshot {
                    data_base64: STANDARD.encode(png()),
                });
                json!({"url": PAGE_URL, "ax_tree": AX_TEXT})
            }
            BrowserAction::Snapshot => json!({"url": PAGE_URL, "ax_tree": AX_TEXT}),
            BrowserAction::Click { selector } => {
                self.state.lock().unwrap().click_writes += 1;
                let (status, code) = match selector.as_str() {
                    "#unauthorized" => (StatusCode::UNAUTHORIZED, "unauthenticated"),
                    "#missing" => (StatusCode::NOT_FOUND, "not_found"),
                    _ => panic!("unexpected test selector"),
                };
                return Err(BridgeReply {
                    status_code: status.as_u16(),
                    body: json!({"code":code}),
                });
            }
            BrowserAction::Wait { .. } => {
                self.state.lock().unwrap().active_action = Some(action.action_id);
                self.barrier.running.add_permits(1);
                self.barrier.released.cancelled().await;
                return Ok(ActionOutcome::Failed {
                    error: cancelled_error(),
                });
            }
            action => panic!("unexpected browser action {action:?}"),
        };
        Ok(ActionOutcome::Succeeded {
            response: BrowserActionResponse {
                context_id: Some("fixture-context".into()),
                page_id: Some("fixture-page".into()),
                result,
                artifacts,
            },
        })
    }

    async fn command(&self, payload: &Value) -> String {
        assert_eq!(payload["user"], "agentui");
        assert_eq!(payload["cwd"], "/run/agentui");
        assert_eq!(payload["stdin"], false);
        let args: Vec<&str> = payload["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let service = args[2];
        assert!(matches!(service, "browser" | "computer"));
        assert_eq!(
            &args[..4],
            [
                "/usr/local/bin/agent-guest-ctl",
                "--service",
                service,
                "--op"
            ]
        );
        let (method, path, file) = match &args[4..] {
            ["health"] => (Method::GET, "/healthz".into(), None),
            ["verify-auth"] => (Method::GET, "/v1/auth/verify".into(), None),
            ["set-policy", "--request-file", file, "--unlink-request"] => {
                (Method::PUT, "/v1/policy".into(), Some(*file))
            }
            ["action", "--request-file", file, "--unlink-request"] => {
                (Method::POST, format!("/v1/{service}/action"), Some(*file))
            }
            ["cancel", "--action-id", id] => {
                self.state
                    .lock()
                    .unwrap()
                    .bridge_cancels
                    .push(service.to_owned());
                (Method::POST, format!("/v1/actions/{id}:cancel"), None)
            }
            args => panic!("unexpected bridge arguments {args:?}"),
        };
        let (token, body) = {
            let mut state = self.state.lock().unwrap();
            let token = if path == "/healthz" {
                None
            } else {
                state.files.get(GUEST_TOKEN_FILE).cloned()
            };
            let body = file.map_or(Value::Null, |file| {
                let id = bridge_file_id(file, BridgeFileKind::Request)
                    .expect("canonical request spool path");
                assert_eq!(id.get_version_num(), 7);
                serde_json::from_slice(&state.files.remove(file).unwrap()).unwrap()
            });
            (token, body)
        };
        let response = self
            .operation("bridge", &method, &path, token.as_deref(), body)
            .await;
        let encoded = serde_json::to_vec(&response).unwrap();
        if encoded.len() <= BRIDGE_INLINE_BYTES {
            return String::from_utf8(encoded).unwrap();
        }
        let mut state = self.state.lock().unwrap();
        let path = format!("{BRIDGE_RESPONSE_DIR}/resp_{}.json", Uuid::now_v7());
        let mut receipt = BridgeFile {
            response_file: path.clone(),
            sha256: hex::encode(Sha256::digest(&encoded)),
            size_bytes: encoded.len(),
        };
        match state.spill_fault {
            Some(SpillFault::Hash) => receipt.sha256 = "00".repeat(32),
            Some(SpillFault::Size) => receipt.size_bytes += 1,
            None => {}
        }
        state.files.insert(path, encoded);
        serde_json::to_string(&receipt).unwrap()
    }

    fn file(&self, operation: &str, payload: &Value) -> Response {
        assert_eq!(payload["user"], "agentui");
        let path = payload["path"].as_str().unwrap();
        let request = bridge_file_id(path, BridgeFileKind::Request).is_some();
        let response = bridge_file_id(path, BridgeFileKind::Response).is_some();
        assert!(
            path == GUEST_TOKEN_FILE || request || response,
            "unexpected guest file path {path}"
        );
        let mut state = self.state.lock().unwrap();
        match operation {
            "files:write" => {
                assert!(!response);
                assert_eq!(payload["parents"], request);
                assert_eq!(payload["append"], false);
                let data = STANDARD
                    .decode(payload["data_base64"].as_str().unwrap())
                    .unwrap();
                let length = data.len();
                state.files.insert(path.to_owned(), data);
                Json(json!({ "bytes_written": length })).into_response()
            }
            "files:remove" => {
                assert_ne!(path, GUEST_TOKEN_FILE);
                if response {
                    state.cleaned_responses += 1;
                }
                state.files.remove(path);
                Json(json!({ "ok": true })).into_response()
            }
            "files:stat" => {
                assert!(response);
                let file = state.files.get(path).unwrap();
                Json(
                    json!({"entry": { "path": path, "name": path.rsplit('/').next(),
                    "file_type": "file", "size_bytes": file.len(), "mode": 384,
                    "owner_uid": 1001, "owner_gid": 1001, "link_count": 1 }}),
                )
                .into_response()
            }
            "files:read" => {
                assert!(response);
                let file = state.files.get(path).unwrap();
                assert_eq!(payload["offset"], 0);
                assert_eq!(payload["length"], file.len());
                (
                    [(header::CONTENT_TYPE, "application/octet-stream")],
                    file.clone(),
                )
                    .into_response()
            }
            operation => panic!("unexpected guest file operation {operation}"),
        }
    }
}

async fn native_guest(State(guest): State<Guest>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    if let Some((_, path)) = path.split_once("/proxy/") {
        let (parts, body) = request.into_parts();
        let data = to_bytes(body, BRIDGE_INLINE_BYTES).await.unwrap();
        let body = if data.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&data).unwrap()
        };
        assert_ne!(
            parts.headers[header::AUTHORIZATION],
            format!("Bearer {SPACE_KEY}")
        );
        let token = parts
            .headers
            .get(GUEST_TOKEN_HEADER)
            .map(|value| value.as_bytes());
        let reply = guest
            .operation("port", &parts.method, &format!("/{path}"), token, body)
            .await;
        return (
            StatusCode::from_u16(reply.status_code).unwrap(),
            Json(reply.body),
        )
            .into_response();
    }
    if path.ends_with("/port-sessions") {
        let (parts, body) = request.into_parts();
        let data = to_bytes(body, BRIDGE_INLINE_BYTES).await.unwrap();
        let payload: Value = serde_json::from_slice(&data).unwrap();
        {
            let mut state = guest.state.lock().unwrap();
            state.port_requests += 1;
            state.observed_ports.push(payload["port"].as_u64().unwrap());
        }
        return next.run(Request::from_parts(parts, Body::from(data))).await;
    }
    let resource = path.rsplit('/').next().unwrap();
    if resource.starts_with("files:") || resource == "commands" {
        let (parts, body) = request.into_parts();
        assert_eq!(
            parts.headers[header::AUTHORIZATION],
            format!("Bearer {SPACE_KEY}")
        );
        let mut payload: Value =
            serde_json::from_slice(&to_bytes(body, BRIDGE_INLINE_BYTES).await.unwrap()).unwrap();
        if resource.starts_with("files:") {
            return guest.file(resource, &payload);
        }
        // Keep the real Mock SPACE command/SSE attachment path. Only the process
        // that prints the simulated guest CLI response is substituted.
        let output = guest.command(&payload).await;
        payload["cwd"] = json!("/home/user/workspace");
        payload["command"] = json!(["/usr/bin/printf", "%s", output]);
        let body = serde_json::to_vec(&payload).unwrap();
        return next.run(Request::from_parts(parts, Body::from(body))).await;
    }
    next.run(request).await
}

fn png() -> Vec<u8> {
    let mut image = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9WlTMYQAAAAASUVORK5CYII=").unwrap();
    image.resize(80 * 1024, 0);
    image
}

fn cancelled_error() -> ToolError {
    ToolError {
        code: ToolErrorCode::Cancelled,
        message: "fixture acknowledged cancellation".into(),
        retryable: false,
        details: Value::Null,
    }
}

struct Fixture {
    directory: TempDir,
    guest: Guest,
    _native: HttpServer,
    http: HttpServer,
    client: reqwest::Client,
}

impl Fixture {
    async fn start(ports: bool, configure: impl FnOnce(&mut GatewayConfig)) -> Self {
        let guest = Guest::new();
        let mut mock = MockConfig::new(SPACE_KEY);
        mock.port_sessions_enabled = ports;
        let native = HttpServer::start(
            mock_router(MockSpace::local(mock).unwrap())
                .layer(middleware::from_fn_with_state(guest.clone(), native_guest)),
        )
        .await;
        let space =
            SpaceClient::new(SpaceConfig::new(&native.base, &native.base, SPACE_KEY).unwrap())
                .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut config = GatewayConfig::new(directory.path());
        config.operation_timeout = Duration::from_secs(3);
        config.process_control_timeout = Duration::from_secs(3);
        configure(&mut config);
        let gateway = Gateway::open(config, space).await.unwrap();
        let http = HttpServer::start(http_router(
            gateway,
            HttpAuth::new([GATEWAY_KEY], [ORIGIN]).unwrap(),
        ))
        .await;
        let client = reqwest::Client::builder()
            .timeout(LIMIT)
            .no_proxy()
            .build()
            .unwrap();
        Self {
            directory,
            guest,
            _native: native,
            http,
            client,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.http.base))
            .bearer_auth(GATEWAY_KEY)
    }

    async fn call(&self, input: Value) -> (StatusCode, Value) {
        self.call_tool("run_browser", input).await
    }

    async fn call_tool(&self, tool: &str, input: Value) -> (StatusCode, Value) {
        let response = self
            .post("/v1/tools/call")
            .json(&json!({"tool":tool,"input":input}))
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }

    async fn rpc(&self, session: Option<&str>, input: Value) -> reqwest::Response {
        let request = self
            .post("/mcp")
            .header(header::ORIGIN, ORIGIN)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&input);
        if let Some(session) = session {
            request.header("MCP-Session-Id", session)
        } else {
            request
        }
        .send()
        .await
        .unwrap()
    }

    async fn mcp_session(&self) -> String {
        let init = self.rpc(None, json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})).await;
        let session = init.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            mcp_json(init).await["result"]["protocolVersion"],
            "2025-11-25"
        );
        assert_eq!(
            self.rpc(
                Some(&session),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .await
            .status(),
            StatusCode::ACCEPTED
        );
        session
    }
}

async fn mcp_json(response: reqwest::Response) -> Value {
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|_| {
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|line| serde_json::from_str(line).ok())
            .next_back()
            .unwrap_or_else(|| panic!("missing JSON-RPC response: {text}"))
    })
}

fn input(id: &str, action: &str) -> Value {
    json!({"call_id":id,"session_id":"phase4-fixture-workspace","action":action,"timeout_ms":8000})
}

#[tokio::test]
async fn auto_falls_back_to_bridge_and_checks_spilled_results_before_storing_artifacts() {
    let fixture = Fixture::start(false, |_| {}).await;
    let screenshot = input("phase4-screenshot", "screenshot");
    let (status, body) = fixture.call(screenshot.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let observed: ToolCallResponse = serde_json::from_value(body).unwrap();
    assert_eq!(observed.status, ToolCallStatus::Succeeded);
    assert_eq!(observed.result["data"]["url"], PAGE_URL);
    let artifact = &observed.artifacts[0];
    let image = png();
    assert_eq!(artifact.sha256, hex::encode(Sha256::digest(&image)));
    assert_eq!(artifact.size_bytes, image.len() as u64);
    let download = fixture
        .client
        .get(format!(
            "{}/v1/artifacts/{}",
            fixture.http.base, artifact.artifact_id
        ))
        .bearer_auth(GATEWAY_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(download.bytes().await.unwrap().as_ref(), image);

    let (status, replay) = fixture.call(screenshot).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["redacted_on_replay"], true);
    assert_eq!(replay["result"]["url_origin"], "https://example.test");
    for private in ["private-fixture-path", "fixture-query", AX_TEXT] {
        assert!(!replay.to_string().contains(private));
        for file in ["gateway.sqlite3", "gateway.sqlite3-wal"] {
            if let Ok(bytes) = std::fs::read(fixture.directory.path().join(file)) {
                assert!(
                    !bytes
                        .windows(private.len())
                        .any(|window| window == private.as_bytes())
                );
            }
        }
    }
    {
        let state = fixture.guest.state.lock().unwrap();
        assert_eq!(state.screenshots, 1);
        assert_eq!(state.cleaned_responses, 1);
        assert_ne!(state.port_requests, 0);
        assert_eq!(state.operations[0], ("bridge".into(), "/healthz".into()));
        assert_eq!(state.files.len(), 1, "only the guest token remains");
    }
    for (kind, error) in [("hash", SpillFault::Hash), ("size", SpillFault::Size)] {
        fixture.guest.state.lock().unwrap().spill_fault = Some(error);
        let (status, corrupted) = fixture
            .call(input(&format!("phase4-corrupt-spill-{kind}"), "screenshot"))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{kind}: {corrupted}");
        assert_eq!(corrupted["error"]["code"], "OUTCOME_UNKNOWN");
        assert_eq!(corrupted["artifacts"], json!([]));
    }
    assert_eq!(fixture.guest.state.lock().unwrap().cleaned_responses, 3);
}

#[tokio::test]
async fn port_write_with_ambiguous_auth_or_route_response_is_dispatched_once() {
    let fixture = Fixture::start(true, |_| {}).await;
    for (index, selector) in ["#unauthorized", "#missing"].into_iter().enumerate() {
        let id = format!("phase4-ambiguous-{index}");
        let mut call = input(&id, "click");
        call["selector"] = json!(selector);
        let (status, first) = fixture.call(call.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{first}");
        assert_eq!(first["status"], "indeterminate");
        assert_eq!(first["error"]["code"], "OUTCOME_UNKNOWN");
        assert_eq!(first["error"]["retryable"], false);
        let (_, replay) = fixture.call(call).await;
        assert_eq!(replay["error"]["code"], "OUTCOME_UNKNOWN");
        assert_eq!(fixture.guest.state.lock().unwrap().click_writes, index + 1);
    }
    assert!(
        fixture
            .guest
            .state
            .lock()
            .unwrap()
            .operations
            .iter()
            .all(|(channel, _)| channel == "port")
    );
}

#[tokio::test]
async fn mcp_cancel_waits_for_guest_confirmation_before_unlocking_browser_writes() {
    let fixture = Arc::new(
        Fixture::start(true, |config| {
            config.guest_transport = GuestTransportMode::PortSessionOnly;
            config.ui_busy_policy = BusyPolicy::Reject;
        })
        .await,
    );
    let client_session = fixture.mcp_session().await;
    let tools = mcp_json(
        fixture
            .rpc(
                Some(&client_session),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            )
            .await,
    )
    .await;
    let public_schemas: Value = fixture
        .client
        .get(format!("{}/v1/tools/schemas", fixture.http.base))
        .bearer_auth(GATEWAY_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let browser = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "run_browser")
        .unwrap();
    assert_eq!(browser["inputSchema"], public_schemas["run_browser"]);

    let waiting = tokio::spawn({
        let fixture = fixture.clone();
        let client_session = client_session.clone();
        async move {
            fixture.rpc(Some(&client_session), json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"run_browser","arguments":input("phase4-cancel-browser", "wait")}})).await
        }
    });
    take(&fixture.guest.barrier.running).await;
    let notification = fixture
        .rpc(
            Some(&client_session),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":3,"reason":"fixture cancellation"}}),
        )
        .await;
    assert_eq!(notification.status(), StatusCode::ACCEPTED);
    take(&fixture.guest.barrier.requested).await;

    let (status, busy) = fixture
        .call(input("phase4-busy-browser", "screenshot"))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{busy}");
    assert_eq!(busy["error"]["code"], "IN_FLIGHT");
    assert_eq!(fixture.guest.state.lock().unwrap().screenshots, 0);
    fixture.guest.barrier.confirm.add_permits(1);
    let _ = timeout(LIMIT, waiting).await.unwrap().unwrap();

    let terminal = timeout(LIMIT, async {
        loop {
            let result = fixture
                .post("/v1/tools/calls/phase4-cancel-browser:cancel")
                .send()
                .await
                .unwrap();
            if result.status() == StatusCode::OK {
                break result.json::<Value>().await.unwrap();
            }
            assert_eq!(result.status(), StatusCode::ACCEPTED);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(terminal["response"]["error"]["code"], "CANCELLED");
    let (status, next) = fixture
        .call(input("phase4-browser-after-cancel", "snapshot"))
        .await;
    assert_eq!(status, StatusCode::OK, "{next}");
}

#[tokio::test]
async fn cancellation_receipt_from_other_boot_keeps_browser_recovery_pending() {
    let fixture = Arc::new(Fixture::start(true, |_| {}).await);
    fixture.guest.state.lock().unwrap().cancel_boot = Some(Uuid::now_v7());
    let waiting = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.call(input("phase4-reboot-cancel", "wait")).await }
    });
    take(&fixture.guest.barrier.running).await;
    assert_eq!(
        fixture
            .post("/v1/tools/calls/phase4-reboot-cancel:cancel")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    take(&fixture.guest.barrier.requested).await;
    fixture.guest.barrier.confirm.add_permits(1);
    let (status, cancelled) = timeout(LIMIT, waiting).await.unwrap().unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{cancelled}");
    assert_eq!(cancelled["error"]["code"], "OUTCOME_UNKNOWN");

    let (status, following) = fixture
        .call(input("phase4-reboot-following", "screenshot"))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{following}");
    assert_eq!(fixture.guest.state.lock().unwrap().screenshots, 0);
}

#[tokio::test]
async fn phase3_can_reopen_its_database_after_phase4_applies_browser_migrations() {
    static PHASE3_MIGRATOR: Migrator = sqlx::migrate!("./migrations");
    let directory = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(directory.path().join("gateway.sqlite3"))
        .create_if_missing(true);
    let mut phase3 = SqliteConnection::connect_with(&options).await.unwrap();
    PHASE3_MIGRATOR.run(&mut phase3).await.unwrap();
    let workspace = "legacy-workspace";
    let mut request: RunCodeInput = serde_json::from_value(json!({
        "session_id":"legacy-session", "language":"shell", "code":"printf legacy"
    }))
    .unwrap();
    let fingerprint = Sha256::digest(
        serde_json::to_vec(&("run_code", &request.session_id, workspace, &request)).unwrap(),
    );
    let legacy = json!({
        "status":"succeeded",
        "code":{"outcome":{"exited":0},"exit_code":0,"truncation_reason":null},
        "artifacts":[],"error":null,"usage":ToolUsage::default(),
    })
    .to_string();
    sqlx::query(sql!(
        "INSERT INTO workspaces
        (id, tenant_id, session_id, topology, state, created_at, updated_at)
        VALUES (?, 'local', ?, 'unified', 'active', 1, 1)"
    ))
    .bind(workspace)
    .bind(&request.session_id)
    .execute(&mut phase3)
    .await
    .unwrap();
    sqlx::query(sql!("INSERT INTO tool_calls
        (call_id, workspace_id, tool, request_fingerprint, state, created_at, completed_at, replay_json)
        VALUES ('legacy-call', ?, 'run_code', ?, 'succeeded', 1, 2, ?)"))
        .bind(workspace).bind(fingerprint.as_slice()).bind(&legacy).execute(&mut phase3).await.unwrap();
    phase3.close().await.unwrap();

    let url = "http://127.0.0.1:8080";
    let space = SpaceClient::new(SpaceConfig::new(url, url, SPACE_KEY).unwrap()).unwrap();
    let phase4 = Gateway::open(GatewayConfig::new(directory.path()), space)
        .await
        .unwrap();
    request.call_id = Some("legacy-call".into());
    let replay = phase4.run_code(request).await.unwrap();
    assert_eq!(replay.status, ToolCallStatus::Succeeded);
    assert!(replay.redacted_on_replay);
    assert_eq!(replay.result["exit_code"], 0);
    phase4.shutdown().await;
    drop(phase4);

    let mut rolled_back = SqliteConnection::connect_with(&options).await.unwrap();
    let pending: i64 = sqlx::query_scalar(sql!("SELECT COUNT(*) FROM pending_ui_actions"))
        .fetch_one(&mut rolled_back)
        .await
        .unwrap();
    assert_eq!(pending, 0);
    PHASE3_MIGRATOR.run(&mut rolled_back).await.unwrap();
    let preserved: String = sqlx::query_scalar(sql!(
        "SELECT replay_json FROM tool_calls WHERE call_id = 'legacy-call'"
    ))
    .fetch_one(&mut rolled_back)
    .await
    .unwrap();
    assert_eq!(preserved, legacy);
}

#[tokio::test]
async fn computer_uses_both_transports_and_returns_the_same_stale_frame_error_over_mcp() {
    for ports in [true, false] {
        let fixture = Fixture::start(ports, |_| {}).await;
        let observation = input("computer-observe", "observe");
        let (status, observed) = fixture.call_tool("run_computer", observation.clone()).await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["result"]["frame_id"], "frm_192_2");
        assert_eq!(
            observed["result"]["frames"][0]["artifact_id"],
            observed["artifacts"][0]["artifact_id"]
        );
        assert_eq!(
            observed["artifacts"][0]["sha256"],
            hex::encode(Sha256::digest(png()))
        );
        let (_, replay) = fixture.call_tool("run_computer", observation).await;
        assert_eq!(replay["redacted_on_replay"], true);
        assert_eq!(replay["result"], json!({"frame_id":"frm_192_2"}));

        let session = fixture.mcp_session().await;
        let mut click = input("computer-stale-http", "click");
        click["x"] = json!(10);
        click["y"] = json!(20);
        click["expected_frame_id"] = json!("frm_99_1");
        let (status, stale) = fixture.call_tool("run_computer", click.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(stale["error"]["code"], "STALE_FRAME");
        assert_eq!(stale["error"]["details"]["current_frame_id"], "frm_192_2");
        click["call_id"] = json!("computer-stale-mcp");
        let mcp = mcp_json(fixture.rpc(Some(&session), json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_computer","arguments":click}
        })).await).await;
        assert_eq!(mcp["result"]["isError"], true);
        assert_eq!(mcp["result"]["structuredContent"]["error"], stale["error"]);

        let state = fixture.guest.state.lock().unwrap();
        assert_eq!(state.computer_calls, 3);
        assert!(state.observed_ports.contains(&892));
        assert!(state.operations.contains(&(
            if ports { "port" } else { "bridge" }.into(),
            "/v1/computer/action".into()
        )));
        assert_eq!(state.cleaned_responses, usize::from(!ports));
    }
}

#[tokio::test]
async fn computer_cancellation_holds_the_shared_desktop_lock_until_guest_cleanup() {
    for mismatched_boot in [false, true] {
        let fixture = Arc::new(
            Fixture::start(!mismatched_boot, |config| {
                config.ui_busy_policy = BusyPolicy::Reject
            })
            .await,
        );
        if mismatched_boot {
            fixture.guest.state.lock().unwrap().cancel_boot = Some(Uuid::now_v7());
        }
        let waiting = tokio::spawn({
            let fixture = fixture.clone();
            async move {
                let mut wait = input("computer-cancel", "wait");
                wait["duration_ms"] = json!(7000);
                fixture.call_tool("run_computer", wait).await
            }
        });
        take(&fixture.guest.barrier.running).await;
        let cancel = fixture
            .post("/v1/tools/calls/computer-cancel:cancel")
            .send()
            .await
            .unwrap();
        assert_eq!(cancel.status(), StatusCode::ACCEPTED);
        take(&fixture.guest.barrier.requested).await;
        let (status, busy) = fixture
            .call(input("browser-during-computer", "screenshot"))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(busy["error"]["code"], "IN_FLIGHT");
        assert_eq!(fixture.guest.state.lock().unwrap().screenshots, 0);
        fixture.guest.barrier.confirm.add_permits(1);
        let (_, cancelled) = timeout(LIMIT, waiting).await.unwrap().unwrap();
        if mismatched_boot {
            assert_eq!(cancelled["error"]["code"], "OUTCOME_UNKNOWN");
            let options = SqliteConnectOptions::new()
                .filename(fixture.directory.path().join("gateway.sqlite3"));
            let mut db = SqliteConnection::connect_with(&options).await.unwrap();
            let id: String = sqlx::query_scalar(sql!("SELECT action_id FROM pending_ui_actions"))
                .fetch_one(&mut db)
                .await
                .unwrap();
            assert!(
                Uuid::parse_str(&id).is_err(),
                "phase 4 must fail closed on this stored ID"
            );
            fixture.guest.state.lock().unwrap().cancel_boot = None;
        } else {
            assert_eq!(cancelled["error"]["code"], "CANCELLED");
        }
        let (status, after) = fixture
            .call(input("browser-after-computer", "snapshot"))
            .await;
        assert_eq!(status, StatusCode::OK, "{after}");
        if mismatched_boot {
            assert_eq!(
                fixture.guest.state.lock().unwrap().bridge_cancels,
                ["computer", "computer"]
            );
        }
    }
}
