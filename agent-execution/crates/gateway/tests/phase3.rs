use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use agent_mock_space::{MockConfig, MockSpace, control_plane, data_plane};
use agent_sandbox_protocol::{
    RunCodeInput, ToolCallResponse, ToolCallStatus, WorkspaceLifecycle as Life, WorkspaceTopology,
};
use agent_space_client::{
    SpaceClient, SpaceConfig,
    models::{FileListRequest, PageQuery},
};
use agent_tool_gateway::{
    Gateway, GatewayConfig, HttpAuth, ReplayOptions, WorkspaceAction, http_router,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use http::{StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};

const API_TOKEN: &str = "synthetic-space-key";
const GATEWAY_TOKEN: &str = "synthetic-gateway-key";
const ORIGIN: &str = "http://localhost:8787";
const BUDGET: Duration = Duration::from_secs(8);

macro_rules! sql {
    ($statement:literal) => {
        concat!("/*", module_path!(), ":", line!(), "*/ ", $statement)
    };
}

struct Server {
    base: String,
    task: JoinHandle<()>,
}

impl Server {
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

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Default)]
struct Recorder {
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    gateway_db: Arc<Mutex<Option<PathBuf>>>,
    batches_seen_after_dispatch: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn count(&self, suffix: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with(suffix))
            .count()
    }

    fn payloads(&self, suffix: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with(suffix))
            .map(|(_, body)| body.clone())
            .collect()
    }
}

async fn record(State(recorder): State<Recorder>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    if request.method() != http::Method::GET {
        let (parts, body) = request.into_parts();
        if path.ends_with("/files:write_batch")
            && let Some(id) = parts
                .headers
                .get("idempotency-key")
                .and_then(|key| key.to_str().ok())
                .and_then(|key| key.strip_suffix(":files"))
        {
            let db = recorder.gateway_db.lock().unwrap().clone();
            if let Some(db) = db {
                let mut connection = sqlite(&db).await;
                let state: String =
                    sqlx::query_scalar(sql!("SELECT state FROM tool_calls WHERE call_id = ?"))
                        .bind(id)
                        .fetch_one(&mut connection)
                        .await
                        .unwrap();
                if state == "dispatched" {
                    recorder
                        .batches_seen_after_dispatch
                        .lock()
                        .unwrap()
                        .push(id.to_owned());
                }
            }
        }
        let data = to_bytes(body, 24 * 1024 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
        recorder
            .requests
            .lock()
            .unwrap()
            .push((path.clone(), json.clone()));
        if path == "/v1/sandboxes" && json["template"] == "missing-test-template" {
            return (
                StatusCode::NOT_FOUND,
                axum::Json(json!({
                    "code":"not_found","message":"template not found","retryable":false,"details":[]
                })),
            )
                .into_response();
        }
        return next.run(Request::from_parts(parts, Body::from(data))).await;
    }
    next.run(request).await
}

struct Native {
    space: SpaceClient,
    recorder: Recorder,
    _control: Server,
    _data: Server,
}

impl Native {
    async fn start(config: MockConfig) -> Self {
        Self::start_mock(MockSpace::local(config).unwrap()).await
    }

    async fn start_mock(mock: MockSpace) -> Self {
        let recorder = Recorder::default();
        let control = Server::start(
            control_plane(mock.clone())
                .layer(middleware::from_fn_with_state(recorder.clone(), record)),
        )
        .await;
        let data = Server::start(data_plane(mock)).await;
        let mut config = SpaceConfig::new(&control.base, &data.base, API_TOKEN).unwrap();
        config.poll_interval = Duration::from_millis(10);
        config.request_timeout = Duration::from_secs(3);
        Self {
            space: SpaceClient::new(config).unwrap(),
            recorder,
            _control: control,
            _data: data,
        }
    }
}

struct Fixture {
    directory: TempDir,
    native: Native,
    gateway: Gateway,
    http: Server,
    client: reqwest::Client,
}

impl Fixture {
    async fn start(configure: impl FnOnce(&mut GatewayConfig)) -> Self {
        Self::with_native(MockConfig::new(API_TOKEN), configure).await
    }

    async fn with_native(native: MockConfig, configure: impl FnOnce(&mut GatewayConfig)) -> Self {
        let native = Native::start(native).await;
        let directory = tempfile::tempdir().unwrap();
        let mut config = gateway_config(directory.path());
        configure(&mut config);
        let gateway = Gateway::open(config, native.space.clone()).await.unwrap();
        *native.recorder.gateway_db.lock().unwrap() = Some(directory.path().to_owned());
        let http = Server::start(http_router(
            gateway.clone(),
            HttpAuth::new([GATEWAY_TOKEN], [ORIGIN]).unwrap(),
        ))
        .await;
        let client = reqwest::Client::builder()
            .timeout(BUDGET)
            .no_proxy()
            .build()
            .unwrap();
        Self {
            directory,
            native,
            gateway,
            http,
            client,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.http.base))
            .bearer_auth(GATEWAY_TOKEN)
    }

    async fn call(&self, input: Value) -> (StatusCode, ToolCallResponse) {
        let reply = self
            .post("/v1/tools/call")
            .json(&json!({"tool":"run_code","input":input}))
            .send()
            .await
            .unwrap();
        (reply.status(), reply.json().await.unwrap())
    }

    async fn rpc(&self, session: Option<&str>, input: Value) -> reqwest::Response {
        mcp_request(&self.client, &self.http.base, session, input)
            .send()
            .await
            .unwrap()
    }

    async fn mcp_session(&self) -> String {
        let initialized = self.rpc(None, json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}
        })).await;
        let session = initialized.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let value = mcp_value(initialized).await;
        assert_eq!(value["result"]["protocolVersion"], "2025-11-25");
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

    async fn workspace(&self, session: &str) -> agent_tool_gateway::Workspace {
        self.gateway.create_workspace(session, None).await.unwrap()
    }

    async fn wait_for_file(&self, sandbox: &str, name: &str) {
        timeout(BUDGET, async {
            loop {
                let file = agent_space_client::models::FileStatRequest {
                    path: format!("/home/user/workspace/{name}"),
                    user: Some("user".to_owned()),
                };
                if self.native.space.stat_file(sandbox, &file).await.is_ok() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

fn gateway_config(path: &Path) -> GatewayConfig {
    let mut config = GatewayConfig::new(path);
    config.operation_timeout = Duration::from_secs(3);
    config.process_control_timeout = Duration::from_secs(1);
    config.stop_grace = Duration::from_millis(75);
    config
}

fn input(id: &str, session: &str, language: &str, code: &str) -> Value {
    json!({"call_id":id,"session_id":session,"language":language,"code":code})
}

fn mcp_request(
    client: &reqwest::Client,
    base: &str,
    session: Option<&str>,
    input: Value,
) -> reqwest::RequestBuilder {
    let request = client
        .post(format!("{base}/mcp"))
        .bearer_auth(GATEWAY_TOKEN)
        .header(header::ORIGIN, ORIGIN)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-11-25")
        .json(&input);
    if let Some(session) = session {
        request.header("MCP-Session-Id", session)
    } else {
        request
    }
}

async fn mcp_value(response: reqwest::Response) -> Value {
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap_or_default()
    );
    let text = response.text().await.unwrap();
    if text.starts_with('{') {
        return serde_json::from_str(&text).unwrap();
    }
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|line| serde_json::from_str(line).ok())
        .next_back()
        .unwrap_or_else(|| panic!("no JSON-RPC result in {text}"))
}

async fn sqlite(path: &Path) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path.join("gateway.sqlite3"))
            .busy_timeout(Duration::from_secs(3)),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn staged_multi_language_calls_and_artifacts_share_the_workspace() {
    let fixture = Fixture::start(|config| {
        config.policy.sample_sandbox_stats = true;
        // Local Mock SPACE shares the host UID's RLIMIT_NPROC accounting.
        config.quotas.process_tasks = 4096;
    })
    .await;
    let code = "printf source_fixture_marker > retained.txt; cat seed.txt; cat retained.txt";
    let mut first = input("staged", "shared", "shell", code);
    first["files"] = json!([{"path":"seed.txt","data_base64":"aW5wdXQ6"}]);
    first["collect_artifacts"] = json!(["retained.txt"]);
    let (status, first) = fixture.call(first).await;
    assert_eq!(status, StatusCode::OK, "{first:?}");
    assert_eq!(first.result["stdout"], "input:source_fixture_marker");
    assert_eq!(first.result["output_complete"], true);
    assert!(first.usage.sandbox_snapshot.is_some());
    assert_eq!(
        first.usage.output_bytes,
        "input:source_fixture_marker".len() as u64
    );
    assert_eq!(first.artifacts.len(), 1);
    let late = fixture.gateway.cancel_call("staged").await.unwrap();
    assert_eq!(late.response.unwrap().status, ToolCallStatus::Succeeded);

    let command = fixture.native.recorder.payloads("/commands").pop().unwrap();
    let argv = command["command"].as_array().unwrap();
    assert!(
        argv.last()
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("/home/user/workspace/.agent-run/run_")
    );
    assert!(!command.to_string().contains(code));
    assert_eq!(
        *fixture
            .native
            .recorder
            .batches_seen_after_dispatch
            .lock()
            .unwrap(),
        ["staged"]
    );
    let writes = fixture.native.recorder.payloads("/files:write");
    assert_eq!(writes[0]["path"], *argv.last().unwrap());
    let sbx = first.sandbox_id.as_deref().unwrap();
    let scripts = fixture
        .native
        .space
        .list_files(
            sbx,
            &FileListRequest {
                path: "/home/user/workspace/.agent-run".into(),
                depth: Some(1),
                user: None,
            },
        )
        .await
        .unwrap();
    assert!(scripts.entries.is_empty());
    let create = fixture.native.recorder.payloads("/v1/sandboxes");
    assert_eq!(create[0]["auto_lifecycle"], json!({}));
    assert_eq!(
        create[0]["network_policy"]["egress"]["default_action"],
        "deny"
    );

    let (_, py) = fixture
        .call(input(
            "python",
            "shared",
            "python",
            "print(open('retained.txt').read())",
        ))
        .await;
    assert_eq!(py.workspace_id, first.workspace_id);
    assert_eq!(py.sandbox_id, first.sandbox_id);
    assert_eq!(py.result["stdout"], "source_fixture_marker\n");

    let mut node = input(
        "node",
        "shared",
        "node",
        "console.log(require('fs').readFileSync('retained.txt','utf8'))",
    );
    node["env"] = json!({"PATH":std::env::var("PATH").unwrap()});
    let (_, node) = fixture.call(node).await;
    assert_eq!(node.result["stdout"], "source_fixture_marker\n", "{node:?}");
    assert_eq!(fixture.native.recorder.count("/v1/sandboxes"), 1);

    let artifact = &first.artifacts[0];
    let download = fixture
        .client
        .get(format!(
            "{}/v1/artifacts/{}",
            fixture.http.base, artifact.artifact_id
        ))
        .bearer_auth(GATEWAY_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(
        download.headers()[header::CONTENT_DISPOSITION],
        "attachment"
    );
    let data = download.bytes().await.unwrap();
    assert_eq!(hex::encode(Sha256::digest(&data)), artifact.sha256);
    assert_eq!(data, "source_fixture_marker");

    let mut imported = input(
        "imported",
        "different-workspace",
        "shell",
        "cat artifacts/imported.txt",
    );
    imported["import_artifacts"] =
        json!([{"artifact_id":artifact.artifact_id,"path":"imported.txt"}]);
    let (_, imported) = fixture.call(imported).await;
    assert_eq!(imported.result["stdout"], "source_fixture_marker");
    assert_ne!(imported.sandbox_id, first.sandbox_id);
}

#[tokio::test]
async fn http_and_mcp_use_the_same_schema_and_business_errors() {
    let fixture = Fixture::start(|_| {}).await;
    let call = input("mcp-phase3", "mcp", "shell", "printf mcp");
    let unauth = fixture
        .client
        .post(format!("{}/v1/tools/call", fixture.http.base))
        .json(&json!({"tool":"run_code","input":call}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    for origin in [
        None,
        Some("http://localhost.evil.test"),
        Some("http://localhost:8787/x/.."),
    ] {
        let mut request = fixture
            .post("/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&json!({}));
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    let http_schema: Value = fixture
        .client
        .get(format!("{}/v1/tools/schemas", fixture.http.base))
        .bearer_auth(GATEWAY_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session = fixture.mcp_session().await;
    let list = mcp_value(
        fixture
            .rpc(
                Some(&session),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            )
            .await,
    )
    .await;
    assert_eq!(
        list["result"]["tools"][0]["inputSchema"],
        http_schema["run_code"]
    );
    assert_eq!(
        list["result"]["tools"][0]["outputSchema"],
        http_schema["tool_result"]
    );

    let response = mcp_value(fixture.rpc(Some(&session), json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_code","arguments":call}
    })).await).await;
    let structured = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(structured["result"]["stdout"], "mcp");
    assert_eq!(structured["result"]["output_complete"], true);

    let (status, replay) = fixture.call(call.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(replay.redacted_on_replay);
    assert_eq!(replay.result["stdout"], "");

    let mut different = call;
    different["code"] = json!("printf changed");
    let extra = fixture
        .post("/v1/tools/call")
        .header("idempotency-key", "other")
        .json(&json!({"tool":"run_code","input":different}))
        .send()
        .await
        .unwrap();
    assert_eq!(extra.status(), StatusCode::BAD_REQUEST);
    let http_conflict = fixture
        .post("/v1/tools/call")
        .json(&json!({"tool":"run_code","input":different}))
        .send()
        .await
        .unwrap();
    assert_eq!(http_conflict.status(), StatusCode::CONFLICT);
    let body: Value = http_conflict.json().await.unwrap();
    let mcp_conflict = mcp_value(fixture.rpc(Some(&session), json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"run_code","arguments":different}
    })).await).await;
    assert_eq!(mcp_conflict["result"]["isError"], true);
    assert_eq!(mcp_conflict["result"]["structuredContent"], body);
    assert_eq!(body["error"]["code"], "IDEMPOTENCY_CONFLICT");
    assert_eq!(fixture.native.recorder.count("/commands"), 1);
}

#[tokio::test]
async fn timeout_and_both_cancellation_transports_use_native_process_control() {
    let fixture = Fixture::start(|_| {}).await;
    let workspace = fixture.workspace("stops").await;
    let sandbox = workspace.sandboxes[0].sandbox_id.as_deref().unwrap();
    let mut expires = input(
        "timeout",
        "stops",
        "shell",
        "trap '' TERM; printf still-running; exec /bin/sleep 20",
    );
    expires["timeout_ms"] = json!(500);
    let (status, timed) = fixture.call(expires).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{timed:?}");
    assert_eq!(timed.status, ToolCallStatus::TimedOut);
    assert_eq!(timed.result["stdout"], "still-running");
    assert_eq!(fixture.native.recorder.count(":signal"), 1);
    assert_eq!(fixture.native.recorder.count(":kill"), 1);

    let cancel_input = input(
        "http:cancel-it",
        "stops",
        "shell",
        "trap '' TERM; : > started-http; exec /bin/sleep 20",
    );
    let pending = tokio::spawn(
        fixture
            .post("/v1/tools/call")
            .json(&json!({"tool":"run_code","input":cancel_input}))
            .send(),
    );
    fixture.wait_for_file(sandbox, "started-http").await;
    let cancelling = fixture
        .post("/v1/tools/calls/http:cancel-it:cancel")
        .send()
        .await
        .unwrap();
    assert_eq!(cancelling.status(), StatusCode::ACCEPTED);
    let cancelled: ToolCallResponse = pending.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(cancelled.status, ToolCallStatus::Cancelled);
    assert_eq!(fixture.native.recorder.count(":kill"), 2);
    let late: Value = fixture
        .post("/v1/tools/calls/http:cancel-it:cancel")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(late["response"]["status"], "cancelled");
    assert_eq!(fixture.native.recorder.count(":kill"), 2);

    let session = fixture.mcp_session().await;
    let cancel_input = input(
        "mcp-cancel",
        "stops",
        "shell",
        "trap '' TERM; : > started-mcp; exec /bin/sleep 20",
    );
    let request = mcp_request(
        &fixture.client,
        &fixture.http.base,
        Some(&session),
        json!({
            "jsonrpc":"2.0","id":57,"method":"tools/call","params":{"name":"run_code","arguments":cancel_input}
        }),
    );
    let pending = tokio::spawn(request.send());
    fixture.wait_for_file(sandbox, "started-mcp").await;
    assert_eq!(fixture.rpc(Some(&session), json!({
        "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":57,"reason":"fixture cancellation"}
    })).await.status(), StatusCode::ACCEPTED);
    let replay: Value = timeout(BUDGET, async {
        loop {
            // HTTP can inspect the same durable call when rmcp has suppressed
            // the JSON-RPC result for the explicitly cancelled request.
            let result = fixture
                .post("/v1/tools/call")
                .json(&json!({"tool":"run_code","input":cancel_input}))
                .send()
                .await
                .unwrap();
            let body: Value = result.json().await.unwrap();
            if body["status"] == "cancelled" {
                break body;
            }
            assert_eq!(body["error"]["code"], "IN_FLIGHT");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(replay["error"]["code"], "CANCELLED");
    assert_eq!(fixture.native.recorder.count(":kill"), 3);
    pending.abort();
}

#[tokio::test]
async fn draining_refuses_new_calls_and_distinguishes_pause_suspend_and_delete() {
    let mut native = MockConfig::new(API_TOKEN);
    native.suspend_upload_conflicts = 1;
    let fixture = Fixture::with_native(native, |_| {}).await;
    let workspace = fixture.workspace("lifecycle").await;
    let sandbox = workspace.sandboxes[0].sandbox_id.as_deref().unwrap();
    let code = input(
        "running-work",
        "lifecycle",
        "shell",
        ": > lifecycle-started; exec /bin/sleep 20",
    );
    let running = tokio::spawn(
        fixture
            .post("/v1/tools/call")
            .json(&json!({"tool":"run_code","input":code}))
            .send(),
    );
    fixture.wait_for_file(sandbox, "lifecycle-started").await;
    let post_pause = fixture.post(&format!("/v1/workspaces/{}:pause", workspace.id));
    let pause = tokio::spawn(post_pause.send());
    timeout(BUDGET, async {
        loop {
            let current = fixture.gateway.get_workspace(&workspace.id).await.unwrap();
            if current.state == Life::Draining {
                assert_eq!(current.in_flight_calls, 1);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.native.recorder.count(":pause"), 0);
    let (_, refused) = fixture
        .call(input("too-late", "lifecycle", "shell", "printf no"))
        .await;
    assert_eq!(
        refused.error.unwrap().code,
        agent_sandbox_protocol::ToolErrorCode::SandboxUnavailable
    );
    fixture.gateway.cancel_call("running-work").await.unwrap();
    let _ = running.await.unwrap().unwrap();
    let paused: Value = pause.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(paused["state"], "paused");
    assert_eq!(fixture.native.recorder.count(":pause"), 1);
    let suspended = fixture
        .gateway
        .workspace_action(&workspace.id, WorkspaceAction::Suspend)
        .await
        .unwrap();
    assert_eq!(suspended.state, Life::Suspended);
    let (_, resumed) = fixture
        .call(input(
            "after-wake",
            "lifecycle",
            "shell",
            "test -f lifecycle-started",
        ))
        .await;
    assert_eq!(resumed.status, ToolCallStatus::Succeeded, "{resumed:?}");
    assert_eq!(resumed.sandbox_id.as_deref(), Some(sandbox));
    let deleted = fixture
        .gateway
        .workspace_action(&workspace.id, WorkspaceAction::Delete)
        .await
        .unwrap();
    assert_eq!(deleted.state, Life::Deleted);
    assert!(fixture.native.space.get_sandbox(sandbox).await.is_err());
}

#[tokio::test]
async fn dual_sandbox_create_rolls_back_the_first_role_when_the_second_fails() {
    let fixture = Fixture::start(|config| {
        config.topology = WorkspaceTopology::IsolatedByTool;
        config.ui_template = Some("missing-test-template".into());
    })
    .await;
    let (status, reply) = fixture
        .call(input("fail-ui", "isolated", "shell", "printf never"))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(reply.sandbox_id.is_none());
    let workspace = fixture
        .gateway
        .get_workspace(&reply.workspace_id)
        .await
        .unwrap();
    assert_eq!(workspace.state, Life::Failed);
    assert_eq!(workspace.sandboxes.len(), 2);
    assert!(
        workspace
            .sandboxes
            .iter()
            .all(|role| role.state == Life::Deleted)
    );
    let sandboxes = fixture
        .native
        .space
        .list_sandboxes(&PageQuery::default())
        .await
        .unwrap();
    assert!(sandboxes.data.is_empty());
    assert_eq!(fixture.native.recorder.count("/commands"), 0);
}

#[tokio::test]
async fn gateway_limits_paths_artifacts_and_output_before_dispatch() {
    let fixture = Fixture::start(|config| {
        config.quotas.max_output_bytes = 4;
        config.quotas.max_artifact_bytes = 3;
    })
    .await;
    let mut escaped = input("escape", "limits", "shell", "printf never");
    escaped["files"] = json!([{"path":"../private","data_base64":"YQ=="}]);
    let (status, response) = fixture.call(escaped).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(response.sandbox_id.is_none());
    assert_eq!(fixture.native.recorder.count("/v1/sandboxes"), 0);
    let (status, response) = fixture
        .call(input("cut", "limits", "shell", "printf alphanumeric"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response.result["stdout"], "alph");
    assert_eq!(response.result["output_complete"], false);
    assert_eq!(response.result["truncation_reason"], "gateway_limit");
    let mut request = input(
        "artifact-limit",
        "limits",
        "shell",
        "printf 1234 > too-large",
    );
    request["collect_artifacts"] = json!(["too-large"]);
    let (status, result) = fixture.call(request).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(result.artifacts.is_empty());
}

#[tokio::test]
async fn restart_resumes_only_calls_committed_before_dispatch() {
    use agent_space_client::models::{FileReadRequest, FileWriteBatchEntry, FileWriteBatchRequest};
    use futures_util::TryStreamExt;

    let native = Native::start(MockConfig::new(API_TOKEN)).await;
    let dir = tempfile::tempdir().unwrap();
    let config = gateway_config(dir.path());
    let first = Gateway::open(config.clone(), native.space.clone())
        .await
        .unwrap();
    let workspace = first.create_workspace("crash-fixture", None).await.unwrap();
    assert!(
        Gateway::open(config.clone(), native.space.clone())
            .await
            .is_err()
    );
    let sandbox = workspace.sandboxes[0].sandbox_id.as_deref().unwrap();
    let timestamp = jiff::Timestamp::now().as_second();
    let mut connection = sqlite(dir.path()).await;
    let mut tests = Vec::new();

    for (id, boundary) in [
        ("before-commit", "admitted"),
        ("before-request", "dispatched"),
        ("after-request", "dispatched"),
    ] {
        let mut request = input(id, "crash-fixture", "shell", "printf executed");
        request["files"] = json!([{"path":format!("{id}.txt"),"data_base64":"eA=="}]);
        let typed: RunCodeInput = serde_json::from_value(request).unwrap();
        let mut canonical = typed.clone();
        canonical.call_id = None;
        let fingerprint = Sha256::digest(
            serde_json::to_vec(&("run_code", &typed.session_id, &workspace.id, canonical)).unwrap(),
        );
        let dispatched = boundary == "dispatched";
        sqlx::query(sql!("INSERT INTO tool_calls
            (call_id, workspace_id, tool, request_fingerprint, state, sandbox_id, dispatched_at, created_at)
            VALUES (?, ?, 'run_code', ?, ?, ?, ?, ?)"))
            .bind(id).bind(&workspace.id).bind(fingerprint.as_slice()).bind(boundary)
            .bind(dispatched.then_some(sandbox)).bind(dispatched.then_some(timestamp)).bind(timestamp)
            .execute(&mut connection).await.unwrap();
        if id == "after-request" {
            native
                .space
                .write_file_batch(
                    sandbox,
                    &FileWriteBatchRequest {
                        entries: vec![FileWriteBatchEntry {
                            path: format!("/home/user/workspace/{id}.txt"),
                            data_base64: "eA==".into(),
                            append: false,
                        }],
                        user: Some("user".into()),
                        parents: true,
                    },
                    "after-request:files",
                )
                .await
                .unwrap();
        }
        tests.push((id, typed));
    }
    first.shutdown().await;
    drop(first);

    let gateway = Gateway::open(config, native.space.clone()).await.unwrap();
    for (id, request) in tests {
        let response = gateway.run_code(request.clone()).await.unwrap();
        if id == "before-commit" {
            assert_eq!(response.status, ToolCallStatus::Succeeded);
            assert_eq!(response.result["stdout"], "executed");
        } else {
            assert_eq!(response.status, ToolCallStatus::Indeterminate);
            let error = response.error.as_ref().unwrap();
            assert_eq!(
                error.code,
                agent_sandbox_protocol::ToolErrorCode::OutcomeUnknown
            );
            assert!(!error.retryable);
        }
        let duplicate = gateway.run_code(request).await.unwrap();
        assert!(duplicate.redacted_on_replay);
        assert_eq!(duplicate.status, response.status);
    }
    assert_eq!(native.recorder.count("/files:write_batch"), 2);
    assert_eq!(native.recorder.count("/commands"), 1);

    let bytes: Vec<_> = native
        .space
        .read_file(
            sandbox,
            &FileReadRequest {
                path: "/home/user/workspace/after-request.txt".into(),
                offset: 0,
                length: 10,
                user: None,
            },
        )
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(bytes.concat(), b"x");
    gateway.shutdown().await;
}

#[tokio::test]
async fn replay_metadata_survives_encrypted_payload_expiry_without_plaintext() {
    let fixture = Fixture::start(|config| {
        config.replay = Some(ReplayOptions::new([7; 32], Duration::from_secs(300)).unwrap());
    })
    .await;
    let secret = "synthetic_secret_stdout_marker";
    let code = format!("printf {secret}");
    let request = input("encrypted", "privacy", "shell", &code);
    let (_, original) = fixture.call(request.clone()).await;
    assert_eq!(original.result["stdout"], secret);

    let mut connection = sqlite(fixture.directory.path()).await;
    let (metadata, encrypted): (String, Vec<u8>) = sqlx::query_as(sql!(
        "SELECT replay_json, encrypted_payload FROM tool_calls WHERE call_id = 'encrypted'"
    ))
    .fetch_one(&mut connection)
    .await
    .unwrap();
    assert!(!metadata.contains(secret));
    assert!(
        !encrypted
            .windows(secret.len())
            .any(|part| part == secret.as_bytes())
    );
    let records: Vec<(String, String, Option<String>)> = sqlx::query_as(sql!(
        "SELECT event, state, error_code FROM audit_events WHERE call_id = 'encrypted'"
    ))
    .fetch_all(&mut connection)
    .await
    .unwrap();
    assert_eq!(
        records,
        [("call_completed".into(), "succeeded".into(), None)]
    );
    let (_, replay) = fixture.call(request.clone()).await;
    assert!(!replay.redacted_on_replay);
    assert_eq!(replay.result["stdout"], secret);

    sqlx::query(sql!(
        "UPDATE tool_calls SET encrypted_expires_at = 0 WHERE call_id = 'encrypted'"
    ))
    .execute(&mut connection)
    .await
    .unwrap();
    let (_, replay) = fixture.call(request).await;
    assert!(replay.redacted_on_replay);
    assert_eq!(replay.result["stdout"], "");
    assert_eq!(replay.result["output_complete"], false);
    let active: (String, Option<Vec<u8>>) = sqlx::query_as(sql!(
        "SELECT replay_json, encrypted_payload FROM tool_calls WHERE call_id = 'encrypted'"
    ))
    .fetch_one(&mut connection)
    .await
    .unwrap();
    assert_eq!(active, (metadata, None));
    assert_eq!(fixture.native.recorder.count("/commands"), 1);
    for name in ["gateway.sqlite3", "gateway.sqlite3-wal"] {
        if let Ok(bytes) = tokio::fs::read(fixture.directory.path().join(name)).await {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|part| part == secret.as_bytes())
            );
        }
    }
}

#[tokio::test]
async fn stdio_binary_serves_run_code_using_the_shared_gateway() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let native = Native::start(MockConfig::new(API_TOKEN)).await;
    let dir = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_agent-tool-gateway"))
        .arg("--mcp-stdio")
        .env("GATEWAY_DATA_DIR", dir.path())
        .env("SPACE_API_URL", &native._control.base)
        .env("SPACE_DATA_PLANE_URL", &native._data.base)
        .env("SPACE_API_TOKEN", API_TOKEN)
        .env_remove("GATEWAY_REPLAY_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();

    writer.write_all(format!("{}\n", json!({
        "jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"stdio-fixture","version":"1"}
        }
    })).as_bytes()).await.unwrap();
    let initial = timeout(BUDGET, reader.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let result: Value = serde_json::from_str(&initial).unwrap();
    assert_eq!(result["result"]["serverInfo"]["name"], "agent-tool-gateway");

    writer
        .write_all(
            format!(
                "{}\n{}\n",
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"run_code","arguments":input("stdio-code","stdio","shell","printf stdio")
                }})
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let line = timeout(BUDGET, reader.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let result: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        result["result"]["structuredContent"]["result"]["stdout"],
        "stdio"
    );
    drop(writer);
    assert!(
        timeout(BUDGET, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn linux_guest_applies_prlimit_and_oom_priority_to_run_code() {
    use agent_mock_space::executor::{DockerSandboxBackend, DockerTarget};
    use std::{collections::BTreeMap, env};

    let target = DockerTarget::new(
        env::var("AGENT_GATEWAY_DOCKER_CONTAINER").expect("task-owned Linux test container"),
        BTreeMap::new(),
    )
    .unwrap();
    let backend = DockerSandboxBackend::new(vec![target]).unwrap();
    let native =
        Native::start_mock(MockSpace::new(MockConfig::new(API_TOKEN), backend).unwrap()).await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = gateway_config(dir.path());
    config.quotas.process_memory_mib = 256;
    config.quotas.process_tasks = 32;
    let gateway = Gateway::open(config, native.space.clone()).await.unwrap();
    let args = input(
        "linux-limits",
        "linux-code",
        "python",
        r#"import json, os, resource
print(json.dumps({"as": resource.getrlimit(resource.RLIMIT_AS), "nproc": resource.getrlimit(resource.RLIMIT_NPROC), "oom": int(open("/proc/self/oom_score_adj").read()), "uid": os.getuid()}))"#,
    );
    let result = gateway
        .run_code(serde_json::from_value(args).unwrap())
        .await
        .unwrap();
    assert_eq!(result.status, ToolCallStatus::Succeeded, "{result:?}");
    let observed: Value = serde_json::from_str(result.result["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(observed["as"], json!([268435456, 268435456]));
    assert_eq!(observed["nproc"], json!([32, 32]));
    assert_eq!(observed["oom"], 500);
    assert_ne!(observed["uid"], 0);
    gateway
        .workspace_action(&result.workspace_id, WorkspaceAction::Delete)
        .await
        .unwrap();
    gateway.shutdown().await;
}
