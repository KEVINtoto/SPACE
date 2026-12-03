use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    process::Output,
    time::Duration,
};

use agent_mock_space::{
    MockConfig, MockSpace,
    executor::{DockerSandboxBackend, DockerTarget},
};
use agent_sandbox_protocol::{ToolCallResponse, ToolCallStatus, WorkspaceTopology};
use agent_space_client::{
    SpaceClient, SpaceConfig,
    network_policy::{EgressDestinationV1, NetworkPolicyV1},
};
use agent_tool_gateway::{Gateway, GatewayConfig, HttpAuth, http_router};
use axum::Router;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    process::Command,
    task::JoinHandle,
    time::{sleep, timeout},
};
use uuid::Uuid;

pub(super) const ORIGIN: &str = "http://127.0.0.1:8787";
pub(super) const PAGE_ORIGIN: &str = "http://127.0.0.1:18999";
const TUNNEL_ORIGIN: &str = "https://127.0.0.1:18997";
const SPACE_KEY: &str = "synthetic-space-e2e";
const GATEWAY_KEY: &str = "synthetic-gateway-e2e";
const OWNER_LABEL: &str = "io.space.agent-e2e";
const LIMIT: Duration = Duration::from_secs(45);

struct Server {
    url: String,
    task: JoinHandle<()>,
}

impl Server {
    async fn listen(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, task }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct Container {
    name: String,
    owner: String,
    ports: BTreeMap<u16, SocketAddr>,
}

async fn docker(args: &[&str]) -> Output {
    timeout(
        LIMIT,
        Command::new("docker")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("Docker command took too long")
    .expect("could not start Docker")
}

impl Container {
    async fn start(image: &str) -> Self {
        let owner = Uuid::now_v7().to_string();
        let name = format!("space-agent-e2e-{owner}");
        let mut container = Self {
            name,
            owner,
            ports: BTreeMap::new(),
        };
        let label = format!("{OWNER_LABEL}={}", container.owner);
        let origins = format!("AGENT_TEST_ALLOW_LOOPBACK_ORIGINS={PAGE_ORIGIN},{TUNNEL_ORIGIN}");
        let output = docker(&[
            "run",
            "--detach",
            "--pull=never",
            "--name",
            &container.name,
            "--label",
            &label,
            "--cap-add=NET_ADMIN",
            "--sysctl",
            "net.ipv4.ip_unprivileged_port_start=1024",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=512m,mode=1777",
            "--publish",
            "127.0.0.1::891",
            "--publish",
            "127.0.0.1::892",
            "--env",
            &origins,
            image,
        ])
        .await;
        assert!(
            output.status.success(),
            "could not start the desktop fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        timeout(LIMIT, async {
            loop {
                let inspect = docker(&[
                    "container",
                    "inspect",
                    "--format",
                    "{{json .State}}",
                    &container.name,
                ])
                .await;
                assert!(inspect.status.success(), "desktop fixture disappeared");
                let state: Value = serde_json::from_slice(&inspect.stdout).unwrap();
                if state["Health"]["Status"] == "healthy" {
                    break;
                }
                assert!(
                    state["Running"] == true,
                    "desktop fixture exited before becoming healthy"
                );
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .expect("desktop daemons did not become healthy");
        for (guest, spec) in [(891, "891/tcp"), (892, "892/tcp")] {
            let mapping = docker(&["port", &container.name, spec]).await;
            assert!(
                mapping.status.success(),
                "could not resolve fixture port {guest}"
            );
            let address = String::from_utf8(mapping.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            container.ports.insert(guest, address);
        }
        container
    }

    fn target(&self) -> DockerTarget {
        DockerTarget::new(&self.name, self.ports.clone()).unwrap()
    }

    pub(super) async fn exec(&self, user: &str, args: &[&str]) -> Output {
        let mut cmd = vec!["exec", "--user", user, &self.name];
        cmd.extend_from_slice(args);
        docker(&cmd).await
    }

    pub(super) async fn restart(&self, service: &str) {
        let result = self
            .exec(
                "root",
                &["/usr/local/bin/agent-sandbox-service", "restart", service],
            )
            .await;
        assert!(
            result.status.success(),
            "restart of {service} failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let owner = std::process::Command::new("docker")
            .args([
                "container",
                "inspect",
                "--format",
                "{{index .Config.Labels \"io.space.agent-e2e\"}}",
                &self.name,
            ])
            .output();
        if !owner.is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == self.owner
        }) {
            return;
        }
        if std::thread::panicking() {
            let _ = std::process::Command::new("docker")
                .args(["logs", "--tail", "20", &self.name])
                .status();
        }
        let removed = std::process::Command::new("docker")
            .args(["rm", "--force", &self.name])
            .output();
        if !removed.is_ok_and(|output| output.status.success()) {
            let message = format!("could not remove owned Docker fixture {}", self.name);
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

pub(super) struct Fixture {
    api: Server,
    gateway: Gateway,
    client: reqwest::Client,
    _native: Server,
    _data: tempfile::TempDir,
    pub(super) desktops: Vec<Container>,
}

impl Fixture {
    pub(super) async fn start(topology: WorkspaceTopology, ports: bool) -> Self {
        assert_eq!(
            std::env::var("AGENT_E2E_DOCKER").as_deref(),
            Ok("1"),
            "set AGENT_E2E_DOCKER=1 to run real desktop fixtures"
        );
        let image =
            std::env::var("AGENT_E2E_IMAGE").unwrap_or_else(|_| "space-agent-sandbox-dev".into());
        let count = if topology == WorkspaceTopology::Unified {
            1
        } else {
            2
        };
        let mut desktops = Vec::with_capacity(count);
        for _ in 0..count {
            desktops.push(Container::start(&image).await);
        }
        let backend =
            DockerSandboxBackend::new(desktops.iter().map(Container::target).collect()).unwrap();
        let mut mock = MockConfig::new(SPACE_KEY);
        mock.port_sessions_enabled = ports;
        let native = Server::listen(agent_mock_space::router(
            MockSpace::new(mock, backend).unwrap(),
        ))
        .await;
        let space =
            SpaceClient::new(SpaceConfig::new(&native.url, &native.url, SPACE_KEY).unwrap())
                .unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut config = GatewayConfig::new(data.path());
        config.template = "agent-sandbox:latest".into();
        config.topology = topology;
        config.operation_timeout = Duration::from_secs(30);
        config.stop_grace = Duration::from_millis(150);
        let mut desktop_policy = NetworkPolicyV1::deny_all();
        desktop_policy
            .egress
            .allow
            .push(EgressDestinationV1::Ip(Ipv4Addr::LOCALHOST.into()));
        config.policy.ui_egress = Some(desktop_policy);
        let gateway = Gateway::open(config, space).await.unwrap();
        let api = Server::listen(http_router(
            gateway.clone(),
            HttpAuth::new([GATEWAY_KEY], [ORIGIN]).unwrap(),
        ))
        .await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(LIMIT)
            .build()
            .unwrap();
        Self {
            api,
            gateway,
            client,
            _native: native,
            _data: data,
            desktops,
        }
    }

    pub(super) async fn shutdown(&self) {
        self.gateway.shutdown().await;
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.api.url))
    }

    pub(super) fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path)
            .bearer_auth(GATEWAY_KEY)
    }

    pub(super) async fn call(
        &self,
        tool: &str,
        session: &str,
        input: Value,
    ) -> (StatusCode, ToolCallResponse) {
        let response = self
            .tool_request(tool, session, input)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        let result =
            serde_json::from_str(&body).unwrap_or_else(|_| panic!("{tool}: {status} {body}"));
        (status, result)
    }

    pub(super) fn tool_request(
        &self,
        tool: &str,
        session: &str,
        mut input: Value,
    ) -> reqwest::RequestBuilder {
        input["session_id"] = json!(session);
        self.post("/v1/tools/call")
            .json(&json!({"tool":tool,"input":input}))
    }

    pub(super) async fn ok(&self, tool: &str, session: &str, input: Value) -> ToolCallResponse {
        let (status, result) = self.call(tool, session, input).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {result:?}");
        assert_eq!(
            result.status,
            ToolCallStatus::Succeeded,
            "{tool}: {result:?}"
        );
        result
    }

    pub(super) async fn artifact(&self, result: &ToolCallResponse, index: usize) -> bytes::Bytes {
        let artifact = &result.artifacts[index];
        let content = self
            .request(
                reqwest::Method::GET,
                &format!("/v1/artifacts/{}", artifact.artifact_id),
            )
            .bearer_auth(GATEWAY_KEY)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(artifact.size_bytes, content.len() as u64);
        assert_eq!(artifact.sha256, hex::encode(Sha256::digest(&content)));
        content
    }

    pub(super) async fn rpc_response(
        &self,
        session: Option<&str>,
        origin: &str,
        input: Value,
    ) -> reqwest::Response {
        let mut request = self
            .post("/mcp")
            .header("Origin", origin)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&input);
        if let Some(session) = session {
            request = request.header("MCP-Session-Id", session);
        }
        request.send().await.unwrap()
    }

    pub(super) async fn mcp_session(&self) -> String {
        let response = self.rpc_response(None, ORIGIN, json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"desktop-fixture","version":"1"}}
        })).await;
        let id = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            Self::rpc_json(response).await["result"]["protocolVersion"],
            "2025-11-25"
        );
        let response = self
            .rpc_response(
                Some(&id),
                ORIGIN,
                json!({
                    "jsonrpc":"2.0","method":"notifications/initialized"
                }),
            )
            .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        id
    }

    pub(super) async fn rpc_json(response: reqwest::Response) -> Value {
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).unwrap_or_else(|_| {
            body.lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .find_map(|line| serde_json::from_str(line).ok())
                .unwrap_or_else(|| panic!("missing MCP response: {body}"))
        })
    }

    pub(super) async fn assert_http_auth(&self) {
        let response = self
            .request(reqwest::Method::POST, "/v1/tools/call")
            .json(
                &json!({"tool":"run_computer","input":{"session_id":"desktop","action":"observe"}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = self
            .rpc_response(
                None,
                "https://example.test",
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            )
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
