use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use agent_mock_space::{MockConfig, MockSpace, control_plane, data_plane};
use agent_sandbox_protocol::tools::OutputTruncationReason as Truncation;
use agent_space_client::{
    Error, SpaceClient, SpaceConfig,
    models::*,
    network_policy::NetworkPolicyV1,
    sse::{CommandReadOptions, ExitSource, ServerFrame},
};
use axum::{
    Json, Router,
    extract::WebSocketUpgrade,
    response::Redirect,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use http::{HeaderMap, Request, StatusCode, header};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::{client::generate_key, derive_accept_key},
        protocol::Role,
    },
};

const KEY: &str = "test-management-token";
const BUDGET: Duration = Duration::from_secs(5);
const SBX: &str = "sbx_019b76da-a800-7000-8000-000000000001";
const PROC: &str = "proc_019b76da-a800-7000-8000-000000000002";
const ATTACH_TOKEN: &str = "dpt_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WORKSPACE: &str = "/home/user/workspace";

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(app: Router) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { address, task }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Harness {
    mock: MockSpace,
    control: Server,
    data: Server,
    client: SpaceClient,
    raw: reqwest::Client,
}

impl Harness {
    async fn new(config: MockConfig) -> Self {
        let mock = MockSpace::local(config).unwrap();
        Self::for_mock(mock).await
    }

    async fn for_mock(mock: MockSpace) -> Self {
        let control = Server::start(control_plane(mock.clone())).await;
        let data = Server::start(data_plane(mock.clone())).await;
        let client = client(&control, &data);
        Self {
            mock,
            control,
            data,
            client,
            raw: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    async fn sandbox(&self) -> SandboxOperationResponse {
        let response = self
            .client
            .create_sandbox(&create_request(), "create-test")
            .await
            .unwrap();
        self.finish(&response).await;
        response
    }

    async fn finish(&self, response: &SandboxOperationResponse) -> OperationRecord {
        self.client
            .wait_operation(&response.operation_id, BUDGET)
            .await
            .unwrap()
    }

    async fn api_get(&self, path: &str) -> Value {
        self.raw
            .get(format!("{}{path}", self.control.url()))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

fn client(control: &Server, data: &Server) -> SpaceClient {
    let mut config = SpaceConfig::new(&control.url(), &data.url(), KEY).unwrap();
    config.poll_interval = Duration::from_millis(10);
    config.request_timeout = BUDGET;
    SpaceClient::new(config).unwrap()
}

fn create_request() -> CreateSandboxRequest {
    CreateSandboxRequest {
        template: "seed:latest".into(),
        runtime: Some(RuntimeKind::Firecracker),
        resources: Some(SandboxResources {
            memory_mib: Some(1024),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn argv(parts: &[&str]) -> CreateCommandRequest {
    CreateCommandRequest {
        command: parts.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(WORKSPACE.to_owned()),
        ..Default::default()
    }
}

fn status(error: &Error) -> StatusCode {
    error.http_failure().expect("HTTP error").status
}

fn baseline() -> Value {
    serde_json::from_str(include_str!("../../../../crates/l40_api/api/src/routes/public_docs/compatibility/m1_openapi_baseline.json")).unwrap()
}

fn validate_wire(baseline: &Value, schema: &Value, sample: &Value) {
    let mut schema = schema.clone();
    schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    schema["components"] = baseline["components"].clone();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(
        validator.is_valid(sample),
        "{:?}",
        validator.iter_errors(sample).collect::<Vec<_>>()
    );
}

fn response_schema<'a>(baseline: &'a Value, path: &str, method: &str, status: &str) -> &'a Value {
    &baseline["paths"][path][method]["responses"][status]["content"]["application/json"]["schema"]
}

#[tokio::test]
async fn sandbox_operations_match_native_wire_and_retry_only_the_suspend_upload_conflict() {
    let mut config = MockConfig::new(KEY);
    config.suspend_upload_conflicts = 1;
    let h = Harness::new(config).await;
    let baseline = baseline();

    let input =
        json!({ "template": "seed:latest", "runtime": "fc", "resources": {"memory_mib":1024} });
    validate_wire(
        &baseline,
        &baseline["paths"]["/sandboxes"]["post"]["requestBody"]["content"]["application/json"]["schema"],
        &input,
    );
    let response = h
        .raw
        .post(format!("{}/v1/sandboxes", h.control.url()))
        .bearer_auth(KEY)
        .header("Idempotency-Key", "create-test")
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let handle: Value = response.json().await.unwrap();
    validate_wire(
        &baseline,
        response_schema(&baseline, "/sandboxes", "post", "202"),
        &handle,
    );
    let accepted: SandboxOperationResponse = serde_json::from_value(handle).unwrap();
    let sbx = &accepted.sandbox_id;
    let operation = h.finish(&accepted).await;
    assert_eq!(operation.state, OperationState::Succeeded);
    let op_wire = h
        .api_get(&format!("/v1/operations/{}", accepted.operation_id))
        .await;
    validate_wire(
        &baseline,
        response_schema(&baseline, "/operations/{operation_id}", "get", "200"),
        &op_wire,
    );
    let sbx_wire = h.api_get(&format!("/v1/sandboxes/{sbx}")).await;
    validate_wire(
        &baseline,
        response_schema(&baseline, "/sandboxes/{sandbox_id}", "get", "200"),
        &sbx_wire,
    );
    assert_eq!(sbx_wire["state"], "running");

    let replay = h
        .client
        .create_sandbox(&create_request(), "create-test")
        .await
        .unwrap();
    assert_eq!(accepted.operation_id, replay.operation_id);
    let mut changed = create_request();
    changed.name = Some("different-request".into());
    let conflict = h
        .client
        .create_sandbox(&changed, "create-test")
        .await
        .unwrap_err();
    assert_eq!(status(&conflict), StatusCode::CONFLICT);
    assert_eq!(
        conflict
            .http_failure()
            .unwrap()
            .error
            .as_ref()
            .unwrap()
            .code,
        "idempotency_conflict"
    );

    h.client
        .create_sandbox(&create_request(), "second")
        .await
        .unwrap();
    let first = h
        .client
        .list_sandboxes(&PageQuery {
            limit: Some(1),
            cursor: None,
        })
        .await
        .unwrap();
    let second = h
        .client
        .list_sandboxes(&PageQuery {
            limit: Some(1),
            cursor: first.next_cursor,
        })
        .await
        .unwrap();
    assert_eq!(first.data[0].id, *sbx);
    assert_ne!(second.data[0].id, *sbx);
    assert!(second.next_cursor.is_none());
    assert_eq!(
        h.client.get_stats(sbx).await.unwrap().memory_max,
        1024 * 1024 * 1024
    );

    // Shared with the SPACE shim, this fixture pins all four external tags,
    // default omissions, and both credential-rule destination shapes.
    let policy_wire: Value = serde_json::from_str(include_str!(
        "../../../../shim/testdata/network-policy-v1.json"
    ))
    .unwrap();
    let policy: NetworkPolicyV1 = serde_json::from_value(policy_wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&policy).unwrap(), policy_wire);
    let update = UpdateSandboxRequest {
        metadata: Some(Metadata::from([(
            "agent".into(),
            MetadataValue::Bool(true),
        )])),
        network_policy: Some(SandboxNetworkPolicyPatch::Set {
            policy: policy.clone(),
        }),
        ..Default::default()
    };
    h.finish(
        &h.client
            .update_sandbox(sbx, &update, "policy")
            .await
            .unwrap(),
    )
    .await;
    let native = h
        .api_get(&format!("/v1/sandboxes/{sbx}/network-policy"))
        .await;
    assert_eq!(native, policy_wire);
    assert_eq!(h.client.get_network_policy(sbx).await.unwrap(), policy);
    assert_eq!(
        h.client.get_sandbox(sbx).await.unwrap().metadata["agent"],
        MetadataValue::Bool(true)
    );

    let stop = h.client.stop_sandbox(sbx, "stop").await.unwrap();
    h.finish(&stop).await;
    assert_eq!(
        h.client.get_sandbox(sbx).await.unwrap().state,
        SandboxState::Stopped
    );
    h.finish(&h.client.start_sandbox(sbx, "start").await.unwrap())
        .await;
    h.finish(&h.client.pause_sandbox(sbx, "pause").await.unwrap())
        .await;
    assert_eq!(
        h.client.get_sandbox(sbx).await.unwrap().state,
        SandboxState::Paused
    );
    h.finish(&h.client.wake_sandbox(sbx, "wake").await.unwrap())
        .await;
    h.finish(&h.client.suspend_sandbox(sbx, "suspend").await.unwrap())
        .await;
    assert_eq!(
        h.client.get_sandbox(sbx).await.unwrap().state,
        SandboxState::Suspended
    );
    let delete = h
        .client
        .delete_sandbox(sbx, "delete", BUDGET)
        .await
        .unwrap();
    assert!(matches!(
        delete.result,
        Some(OperationResult::Sandbox {
            state: SandboxState::Deleted,
            ..
        })
    ));
    let replay = h
        .client
        .request_delete_sandbox(sbx, "delete")
        .await
        .unwrap();
    let failure = h
        .client
        .wait_operation(&replay.operation_id, BUDGET)
        .await
        .unwrap_err();
    assert!(
        matches!(failure, Error::OperationRejected(record) if record.state == OperationState::Failed)
    );
    assert_eq!(
        status(&h.client.get_sandbox(sbx).await.unwrap_err()),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn failed_create_has_no_sandbox_and_terminal_polling_keeps_server_state() {
    let mut config = MockConfig::new(KEY);
    config.fail_create = true;
    let h = Harness::new(config).await;
    let handle = h
        .client
        .create_sandbox(&create_request(), "failed-create")
        .await
        .unwrap();
    assert!(matches!(
        h.client.wait_operation(&handle.operation_id, BUDGET).await,
        Err(Error::OperationRejected(record)) if record.state == OperationState::Failed && record.result.is_none()
    ));
    assert_eq!(
        status(&h.client.get_sandbox(&handle.sandbox_id).await.unwrap_err()),
        StatusCode::NOT_FOUND
    );

    // A server can end an accepted operation with either spelling from the
    // Native contract. It must never be treated as queued or successful.
    for (wire, expected) in [
        ("canceled", OperationState::Canceled),
        ("expired", OperationState::Expired),
    ] {
        let accepted = h
            .api_get(&format!("/v1/operations/{}", handle.operation_id))
            .await;
        let mut record = accepted;
        record["state"] = json!(wire);
        let path = format!("/v1/operations/{}", handle.operation_id);
        let server =
            Server::start(Router::new().route(&path, get(move || async move { Json(record) })))
                .await;
        let error = client(&server, &h.data)
            .wait_operation(&handle.operation_id, BUDGET)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::OperationRejected(record) if record.state == expected));
    }
}

#[tokio::test]
async fn commands_start_at_attach_and_process_control_uses_the_opaque_id() {
    let h = Harness::new(MockConfig::new(KEY)).await;
    let sbx = h.sandbox().await.sandbox_id;
    let baseline = baseline();
    let result = h
        .raw
        .post(format!("{}/v1/sandboxes/{sbx}/commands", h.control.url()))
        .bearer_auth(KEY)
        .header(header::ACCEPT, "application/json")
        .header("Idempotency-Key", "raw-command")
        .json(
            &json!({ "command": ["/bin/sh", "-c", "printf out; printf err >&2"], "timeout": "3s" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::CREATED);
    let handle: Value = result.json().await.unwrap();
    validate_wire(
        &baseline,
        response_schema(&baseline, "/sandboxes/{sandbox_id}/commands", "post", "201"),
        &handle,
    );
    let command: Command = serde_json::from_value(handle).unwrap();
    assert_eq!(
        status(
            &h.client
                .get_process(&sbx, &command.process_id)
                .await
                .unwrap_err()
        ),
        StatusCode::NOT_FOUND
    );
    let mut stream = h
        .client
        .attach_command_events(&command, None)
        .await
        .unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut received_exit = false;
    let wire_schema = &baseline["paths"]["/sessions/{session_id}/events"]["get"]["responses"]["200"]
        ["content"]["text/event-stream"]["x-space-sse-event-data-schema"];
    while let Some(event) = timeout(BUDGET, stream.next()).await.unwrap() {
        let event = event.unwrap();
        validate_wire(
            &baseline,
            wire_schema,
            &serde_json::to_value(&event.frame).unwrap(),
        );
        match event.frame {
            ServerFrame::Stdout { data, .. } => stdout.extend(data),
            ServerFrame::Stderr { data, .. } => stderr.extend(data),
            ServerFrame::ProcessExited { exit_code, .. } => {
                assert_eq!(exit_code, 0);
                received_exit = true;
            }
            _ => {}
        }
    }
    assert_eq!(stdout, b"out");
    assert_eq!(stderr, b"err");
    assert!(received_exit);
    let exit = h
        .api_get(&format!(
            "/v1/sandboxes/{sbx}/processes/{}",
            command.process_id
        ))
        .await;
    validate_wire(
        &baseline,
        response_schema(
            &baseline,
            "/sandboxes/{sandbox_id}/processes/{process_id}",
            "get",
            "200",
        ),
        &exit,
    );
    assert_eq!(exit["state"], "exited");
    assert_eq!(exit["exit_status"], "exited");

    for signal in [15, 9] {
        let handle = h
            .client
            .create_command(
                &sbx,
                &argv(&["/bin/sleep", "30"]),
                &format!("sleep-{signal}"),
            )
            .await
            .unwrap();
        let mut stream = h.client.attach_command_events(&handle, None).await.unwrap();
        let started = timeout(BUDGET, async {
            loop {
                let event = stream.next().await.unwrap().unwrap();
                if matches!(event.frame, ServerFrame::ProcessStarted { .. }) {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        let list = h
            .client
            .list_processes(&sbx, &PageQuery::default())
            .await
            .unwrap();
        assert_eq!(list.data[0].process_id, handle.process_id);
        assert!(list.data[0].pid > 0);
        if signal == 15 {
            assert!(
                h.client
                    .signal_process(&sbx, &handle.process_id, signal)
                    .await
                    .unwrap()
                    .ok
            );
        } else {
            assert!(
                h.client
                    .kill_process(&sbx, &handle.process_id)
                    .await
                    .unwrap()
                    .ok
            );
        }
        drop(stream);
        // A disconnected consumer may briefly still own the first HTTP body;
        // wait for it to close before reattaching with the consumed event ID.
        let resumed = timeout(BUDGET, async {
            loop {
                match h
                    .client
                    .attach_command_events(&handle, started.id.as_deref())
                    .await
                {
                    Ok(stream) => break stream,
                    Err(error) if status(&error) == StatusCode::CONFLICT => {
                        tokio::task::yield_now().await
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .unwrap();
        let replay: Vec<_> = timeout(BUDGET, resumed.try_collect())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !replay
                .iter()
                .any(|event| matches!(event.frame, ServerFrame::ProcessStarted { .. }))
        );
        assert!(replay.iter().any(|event| matches!(event.frame,
            ServerFrame::ProcessExited { status: ProcessExitStatus::Signaled, exit_code, .. } if exit_code == 128 + signal
        )));
        let exited = h
            .client
            .get_process(&sbx, &handle.process_id)
            .await
            .unwrap();
        assert_eq!(exited.signal, Some(signal));
        assert!(
            h.client
                .list_processes(&sbx, &PageQuery::default())
                .await
                .unwrap()
                .data
                .is_empty()
        );
    }
}

#[tokio::test]
async fn native_file_routes_share_the_command_workspace() {
    let h = Harness::new(MockConfig::new(KEY)).await;
    let sbx = h.sandbox().await.sandbox_id;
    let dir = format!("{WORKSPACE}/fixtures");
    let script = format!("{dir}/print.sh");
    h.client
        .mkdir(
            &sbx,
            &FileMkdirRequest {
                path: dir.clone(),
                parents: true,
                user: None,
            },
            "mkdir",
        )
        .await
        .unwrap();
    let write = FileWriteRequest {
        path: script.clone(),
        data_base64: STANDARD.encode(b"printf staged"),
        append: false,
        user: None,
        parents: false,
    };
    assert_eq!(
        h.client
            .write_file(&sbx, &write, "script")
            .await
            .unwrap()
            .bytes_written,
        13
    );
    let handle = h
        .client
        .create_command(&sbx, &argv(&["/bin/sh", &script]), "script-command")
        .await
        .unwrap();
    let output = h
        .client
        .collect_command_output(&handle, CommandReadOptions::default())
        .await
        .unwrap();
    assert!(output.output_complete);
    assert_eq!(output.stdout, b"staged");

    let blob = format!("{dir}/binary");
    let batch = FileWriteBatchRequest {
        entries: vec![FileWriteBatchEntry {
            path: blob.clone(),
            data_base64: STANDARD.encode([0, 255, 128]),
            append: false,
        }],
        user: None,
        parents: false,
    };
    assert_eq!(
        h.client
            .write_file_batch(&sbx, &batch, "batch")
            .await
            .unwrap()
            .files_written,
        1
    );
    let append = FileWriteRequest {
        path: blob.clone(),
        data_base64: STANDARD.encode([63]),
        append: true,
        user: None,
        parents: false,
    };
    for _ in 0..2 {
        assert_eq!(
            h.client
                .write_file(&sbx, &append, "append-once")
                .await
                .unwrap()
                .bytes_written,
            1
        );
    }
    let renamed = format!("{dir}/renamed");
    h.client
        .rename_file(
            &sbx,
            &FileRenameRequest {
                old_path: blob,
                new_path: renamed.clone(),
                user: None,
            },
            "rename",
        )
        .await
        .unwrap();
    let info = h
        .client
        .stat_file(
            &sbx,
            &FileStatRequest {
                path: renamed.clone(),
                user: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(info.entry.size_bytes, 4);
    assert_eq!(info.entry.link_count, Some(1));
    let files = h
        .client
        .list_files(
            &sbx,
            &FileListRequest {
                path: dir,
                depth: Some(1),
                user: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        files
            .entries
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["print.sh", "renamed"]
    );

    let read = FileReadRequest {
        path: renamed.clone(),
        offset: 1,
        length: 3,
        user: None,
    };
    let chunks: Vec<_> = h
        .client
        .read_file(&sbx, &read)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(chunks.concat(), [255, 128, 63]);
    let invalid = FileReadRequest {
        length: 16 * 1024 * 1024 + 1,
        ..read
    };
    assert!(matches!(
        h.client.read_file(&sbx, &invalid).await,
        Err(Error::InvalidInput(_))
    ));

    h.client
        .remove_file(
            &sbx,
            &FileRemoveRequest {
                path: renamed.clone(),
                recursive: false,
                user: None,
            },
            "remove",
        )
        .await
        .unwrap();
    let missing = h
        .client
        .stat_file(
            &sbx,
            &FileStatRequest {
                path: renamed,
                user: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(status(&missing), StatusCode::NOT_FOUND);
    let failure = missing.http_failure().unwrap().error.as_ref().unwrap();
    assert!(
        failure
            .details
            .iter()
            .any(|detail| detail.key == "resource" && detail.value == "path")
    );
}

#[derive(Clone, Copy, Debug)]
enum StreamCase {
    Complete,
    ExitOnly,
    Resync,
    Upstream,
    Limited,
    Lost,
}

#[tokio::test]
async fn command_recovery_keeps_resume_cursor_and_independent_completeness_reasons() {
    for (case, issues) in [
        (StreamCase::Complete, vec![]),
        (StreamCase::ExitOnly, vec![Truncation::RecoveredExitOnly]),
        (StreamCase::Resync, vec![Truncation::ResyncRequired]),
        (StreamCase::Upstream, vec![Truncation::UpstreamTruncated]),
        (StreamCase::Limited, vec![Truncation::GatewayLimit]),
        (StreamCase::Lost, vec![]),
    ] {
        let data_calls = Arc::new(AtomicUsize::new(0));
        let process_reads = Arc::new(AtomicUsize::new(0));
        let data = Server::start(Router::new().route(&format!("/v1/sessions/{PROC}/events"), get({
            let data_calls = data_calls.clone();
            move |headers: HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {ATTACH_TOKEN}"));
                assert_eq!(headers[header::ACCEPT], "text/event-stream");
                let attempt = data_calls.fetch_add(1, Ordering::Relaxed);
                let body = if attempt == 0 {
                    assert!(!headers.contains_key("last-event-id"));
                    concat!(": keep-alive\n", "id: 33\nevent: stdout\n",
                        "data: {\"type\":\"stdout\",\"seq\":7,\"data_base64\":\"Zmlyc3Q=\"}\n\n").to_owned()
                } else {
                    assert_eq!(headers["last-event-id"], "33");
                    match case {
                        StreamCase::ExitOnly | StreamCase::Lost => {
                            "id: 34\ndata: {\"type\":\"process_exited\"}".to_owned()
                        }
                        _ => {
                            let resync = if matches!(case, StreamCase::Resync) {
                                "id: 34\nevent: resync_required\ndata: {\"type\":\"resync_required\",\"reason\":\"cursor_replay_unavailable\"}\n\n"
                            } else { "" };
                            let exit = json!({
                                "type": "process_exited", "process_id": PROC, "exit_code": 0, "status": "exited",
                                "output_truncated": matches!(case, StreamCase::Upstream),
                            });
                            format!("{resync}id: 35\nevent: stderr\ndata: {{\"type\":\"stderr\",\"seq\":8,\"data_base64\":\"bGFzdA==\"}}\n\nid: 36\nevent: process_exited\ndata: {exit}\n\n")
                        }
                    }
                };
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }
        }))).await;
        let control = Server::start(Router::new().route(&format!("/v1/sandboxes/{SBX}/processes/{PROC}"), get({
            let process_reads = process_reads.clone();
            move |headers: HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {KEY}"));
                process_reads.fetch_add(1, Ordering::Relaxed);
                let mut process = json!({ "process_id": PROC, "pid": 321, "command": ["sh"], "cwd": null, "user": null, "tag": null });
                if matches!(case, StreamCase::ExitOnly) {
                    process["state"] = json!("exited");
                    process["exit_code"] = json!(3);
                    process["exit_status"] = json!("exited");
                }
                Json(process)
            }
        }))).await;
        let client = client(&control, &data);
        let command = sample_command(&data);
        let options = CommandReadOptions {
            deadline: BUDGET,
            idle_timeout: BUDGET,
            reattaches: 1,
            max_output_bytes: if matches!(case, StreamCase::Limited) {
                6
            } else {
                1024
            },
        };
        let result = client.collect_command_output(&command, options).await;
        assert_eq!(data_calls.load(Ordering::Relaxed), 2);
        if matches!(case, StreamCase::Lost) {
            assert!(matches!(result, Err(Error::CommandExitUnknown)));
            assert_eq!(process_reads.load(Ordering::Relaxed), 1);
            continue;
        }
        let output = result.unwrap();
        assert_eq!(output.truncation_reasons, issues, "{case:?}");
        assert_eq!(output.output_complete, issues.is_empty(), "{case:?}");
        assert_eq!(output.stdout, b"first");
        let exit_only = matches!(case, StreamCase::ExitOnly);
        assert_eq!(
            process_reads.load(Ordering::Relaxed),
            usize::from(exit_only)
        );
        assert_eq!(
            output.exit_source,
            if exit_only {
                ExitSource::ProcessStatus
            } else {
                ExitSource::Stream
            }
        );
        assert_eq!(output.exit_code, if exit_only { 3 } else { 0 });
        assert_eq!(
            output.stderr,
            match case {
                StreamCase::ExitOnly => &b""[..],
                StreamCase::Limited => &b"l"[..],
                _ => &b"last"[..],
            }
        );
    }
}

fn sample_command(data: &Server) -> Command {
    serde_json::from_value(json!({
        "session_id": PROC, "process_id": PROC, "sandbox_id": SBX,
        "state": "pending", "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z", "expires_at": null,
        "attach": {
            "url": format!("/v1/sessions/{PROC}/attach"),
            "events_url": format!("{}/v1/sessions/{PROC}/events", data.url()),
            "token": ATTACH_TOKEN,
            "expires_at": "2099-01-01T00:00:00Z",
            "token_transport": ["authorization_header"]
        }
    }))
    .unwrap()
}

#[tokio::test]
async fn port_proxy_checks_both_expirations_and_sends_each_write_once() {
    let h = Harness::new(MockConfig::new(KEY)).await;
    let sbx = h.sandbox().await.sandbox_id;
    let calls = Arc::new(AtomicUsize::new(0));
    let guest = Server::start(Router::new().route(
        "/v1/computer/action",
        post({
            let calls = calls.clone();
            move |headers: HeaderMap,
                  axum::extract::Query(query): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >,
                  body: String| async move {
                assert!(!headers.contains_key(header::AUTHORIZATION));
                assert!(!headers.contains_key(header::PROXY_AUTHORIZATION));
                assert_eq!(headers["x-agent-guest-token"], "guest-token");
                assert_eq!(query["test"], "yes");
                assert_eq!(body, "example");
                match calls.fetch_add(1, Ordering::Relaxed) {
                    0 => (StatusCode::UNAUTHORIZED, "guest error"),
                    1 => (StatusCode::NOT_FOUND, "guest error"),
                    _ => panic!("write was replayed"),
                }
            }
        }),
    ))
    .await;
    h.mock.register_port(&sbx, 892, guest.address).unwrap();
    let session = h
        .client
        .prepare_port_session(&sbx, 892, None, "port-initial")
        .await
        .unwrap();
    assert_eq!(
        h.client
            .prepare_port_session(&sbx, 892, Some(&session), "unused")
            .await
            .unwrap()
            .id,
        session.id
    );

    let soon = Timestamp::now()
        .checked_add(Duration::from_secs(20))
        .unwrap();
    let mut old = session.clone();
    old.attach.as_mut().unwrap().expires_at = soon;
    assert!(matches!(
        h.client
            .proxy_request(
                &old,
                Request::post("/v1/computer/action?test=yes")
                    .body("example")
                    .unwrap()
            )
            .await,
        Err(Error::RenewalRequired)
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let refreshed = h
        .client
        .prepare_port_session(&sbx, 892, Some(&old), "port-renew-attach")
        .await
        .unwrap();
    assert_ne!(refreshed.id, old.id);
    let mut old = refreshed.clone();
    old.expires_at = Some(soon);
    let refreshed = h
        .client
        .prepare_port_session(&sbx, 892, Some(&old), "port-renew-session")
        .await
        .unwrap();
    assert_ne!(refreshed.id, old.id);

    for target in ["https://example.test/v1/action", "/%2e%2e/events"] {
        assert!(matches!(
            h.client
                .proxy_request(&refreshed, Request::post(target).body("").unwrap())
                .await,
            Err(Error::InvalidInput(_))
        ));
    }
    for expected in [StatusCode::UNAUTHORIZED, StatusCode::NOT_FOUND] {
        let request = Request::post("/v1/computer/action?test=yes")
            .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
            .header(header::PROXY_AUTHORIZATION, "must-not-cross")
            .header("X-Agent-Guest-Token", "guest-token")
            .body("example")
            .unwrap();
        let result = h.client.proxy_request(&refreshed, request).await.unwrap();
        assert_eq!(result.status(), expected);
        assert_eq!(result.text().await.unwrap(), "guest error");
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let revoked = h.client.revoke_session(&sbx, &refreshed.id).await.unwrap();
    assert_eq!(revoked.state, SessionState::Revoked);
    assert!(revoked.attach.is_none());
    let result = h
        .client
        .proxy_request(&refreshed, Request::get("/healthz").body("").unwrap())
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::UNAUTHORIZED);

    let mut disabled = MockConfig::new(KEY);
    disabled.port_sessions_enabled = false;
    let h = Harness::new(disabled).await;
    let sbx = h.sandbox().await.sandbox_id;
    let result = h
        .client
        .prepare_port_session(&sbx, 892, None, "unavailable")
        .await
        .unwrap_err();
    assert_eq!(status(&result), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn websocket_upgrade_uses_the_same_port_session_without_forwarding_its_token() {
    let h = Harness::new(MockConfig::new(KEY)).await;
    let sbx = h.sandbox().await.sandbox_id;
    let guest = Server::start(Router::new().route(
        "/echo",
        get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            assert_eq!(headers[header::SEC_WEBSOCKET_PROTOCOL], "echo");
            ws.protocols(["echo"]).on_upgrade(|mut socket| async move {
                if let Some(Ok(message)) = socket.recv().await {
                    socket.send(message).await.unwrap();
                }
            })
        }),
    ))
    .await;
    h.mock.register_port(&sbx, 891, guest.address).unwrap();
    let session = h
        .client
        .prepare_port_session(&sbx, 891, None, "echo-port")
        .await
        .unwrap();
    let handshake_key = generate_key();
    let expected_accept = derive_accept_key(handshake_key.as_bytes());
    let request = Request::get("/echo")
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, handshake_key)
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            format!("{}, echo", session.attach.as_ref().unwrap().token),
        )
        .body("")
        .unwrap();
    let response = h.client.proxy_request(&session, request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(response.headers()[header::SEC_WEBSOCKET_PROTOCOL], "echo");
    assert_eq!(
        response.headers()[header::SEC_WEBSOCKET_ACCEPT],
        expected_accept
    );
    let socket = response.upgrade().await.unwrap();
    let mut ws = WebSocketStream::from_raw_socket(socket, Role::Client, None).await;
    timeout(BUDGET, async {
        ws.send(Message::Text("roundtrip".into())).await.unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::Text("roundtrip".into())
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn transport_never_follows_a_redirect_or_sends_credentials_to_an_advertised_foreign_path() {
    let trap_calls = Arc::new(AtomicUsize::new(0));
    let trap = Server::start(Router::new().fallback({
        let trap_calls = trap_calls.clone();
        move || async move {
            trap_calls.fetch_add(1, Ordering::Relaxed);
            StatusCode::OK
        }
    }))
    .await;
    let data_calls = Arc::new(AtomicUsize::new(0));
    let data_path = format!("/v1/sessions/{PROC}/events");
    let redirect = format!("{}/capture", trap.url());
    let data = Server::start(Router::new().route(
        &data_path,
        get({
            let redirect = redirect.clone();
            let data_calls = data_calls.clone();
            move |headers: HeaderMap| async move {
                assert_eq!(
                    headers[header::AUTHORIZATION],
                    format!("Bearer {ATTACH_TOKEN}")
                );
                data_calls.fetch_add(1, Ordering::Relaxed);
                Redirect::temporary(&redirect)
            }
        }),
    ))
    .await;
    let control = Server::start(Router::new().route(
        "/v1/sandboxes",
        post(move |headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {KEY}"));
            Redirect::temporary(&redirect)
        }),
    ))
    .await;
    let client = client(&control, &data);
    let result = client
        .create_sandbox(&create_request(), "redirect")
        .await
        .unwrap_err();
    assert_eq!(status(&result), StatusCode::TEMPORARY_REDIRECT);
    for url in [
        format!("{}{data_path}", trap.url()),
        format!("//{}{}", data.address, data_path),
        format!("{}/wrong{data_path}", data.url()),
        format!("{}/v1/sessions/{PROC}/extra/../events", data.url()),
        format!("{}{data_path}?token=do-not-send", data.url()),
        format!("http://@{}{data_path}", data.address),
    ] {
        let mut handle = sample_command(&data);
        handle.attach.as_mut().unwrap().events_url = Some(url);
        let result = client.attach_command_events(&handle, None).await;
        assert!(matches!(result, Err(Error::UntrustedAttachment)));
    }
    let mut unsafe_handle = sample_command(&data);
    unsafe_handle.attach.as_mut().unwrap().token = KEY.to_owned();
    assert!(matches!(
        client.attach_command_events(&unsafe_handle, None).await,
        Err(Error::MissingAttachment)
    ));
    let result = client
        .attach_command_events(&sample_command(&data), None)
        .await;
    assert!(matches!(result, Err(error) if status(&error) == StatusCode::TEMPORARY_REDIRECT));
    assert_eq!(data_calls.load(Ordering::Relaxed), 1);
    assert_eq!(trap_calls.load(Ordering::Relaxed), 0);
    assert!(SpaceConfig::new("http://192.0.2.1", &data.url(), KEY).is_err());
    assert!(SpaceConfig::new(&control.url(), "http://127.0.0.2", KEY).is_err());
    assert!(SpaceConfig::new(&control.url(), "http://[::1]:8090", KEY).is_ok());
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn docker_backend_routes_commands_files_signals_and_ports_to_the_container() {
    use agent_mock_space::executor::{DockerSandboxBackend, DockerTarget};
    use std::{collections::BTreeMap, env};

    let container =
        env::var("AGENT_MOCK_DOCKER_CONTAINER").expect("task-owned Linux test container");
    let port: SocketAddr = env::var("AGENT_MOCK_DOCKER_HTTP_ADDR")
        .expect("published address for guest HTTP port 891")
        .parse()
        .unwrap();
    let docker = DockerSandboxBackend::new(vec![
        DockerTarget::new(container, BTreeMap::from([(891, port)])).unwrap(),
    ])
    .unwrap();
    let h = Harness::for_mock(MockSpace::new(MockConfig::new(KEY), docker).unwrap()).await;
    let sbx = h.sandbox().await.sandbox_id;

    let directory = format!("{WORKSPACE}/published");
    let path = format!("{directory}/code.sh");
    let request = FileWriteRequest {
        path: path.clone(),
        user: Some("user".into()),
        parents: true,
        append: false,
        data_base64: STANDARD.encode(b"printf 'guest=%s' \"$(id -un)\""),
    };
    h.client
        .write_file(&sbx, &request, "docker-script")
        .await
        .unwrap();
    let info = h
        .client
        .stat_file(
            &sbx,
            &FileStatRequest {
                path: path.clone(),
                user: Some("user".into()),
            },
        )
        .await
        .unwrap();
    assert_ne!(info.entry.owner_uid, 0);
    assert_eq!(info.entry.link_count, Some(1));
    assert_eq!(
        h.client
            .list_files(
                &sbx,
                &FileListRequest {
                    path: directory.clone(),
                    depth: Some(1),
                    user: Some("user".into()),
                }
            )
            .await
            .unwrap()
            .entries,
        [info.entry]
    );
    let command = h
        .client
        .create_command(&sbx, &argv(&["/bin/sh", &path]), "docker-command")
        .await
        .unwrap();
    let output = h
        .client
        .collect_command_output(&command, CommandReadOptions::default())
        .await
        .unwrap();
    assert_eq!(output.stdout, b"guest=user");
    assert!(output.output_complete);

    let path2 = format!("{directory}/served.sh");
    h.client
        .rename_file(
            &sbx,
            &FileRenameRequest {
                old_path: path,
                new_path: path2.clone(),
                user: None,
            },
            "docker-rename",
        )
        .await
        .unwrap();
    let lease = h
        .client
        .prepare_port_session(&sbx, 891, None, "docker-port")
        .await
        .unwrap();
    let response = h
        .client
        .proxy_request(
            &lease,
            Request::get("/published/served.sh").body("").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let chunks: Vec<_> = h
        .client
        .read_file(
            &sbx,
            &FileReadRequest {
                path: path2.clone(),
                offset: 0,
                length: 100,
                user: None,
            },
        )
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(response.bytes().await.unwrap(), chunks.concat());
    h.client
        .remove_file(
            &sbx,
            &FileRemoveRequest {
                path: path2,
                recursive: false,
                user: None,
            },
            "docker-remove",
        )
        .await
        .unwrap();

    let sleep = h
        .client
        .create_command(&sbx, &argv(&["/bin/sleep", "30"]), "docker-sleep")
        .await
        .unwrap();
    let mut stream = h.client.attach_command_events(&sleep, None).await.unwrap();
    let pid = timeout(BUDGET, async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if let ServerFrame::ProcessStarted { pid: Some(pid), .. } = event.frame {
                break pid;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        h.client
            .get_process(&sbx, &sleep.process_id)
            .await
            .unwrap()
            .pid,
        pid
    );
    h.client
        .kill_process(&sbx, &sleep.process_id)
        .await
        .unwrap();
    let exit: Vec<_> = timeout(BUDGET, stream.try_collect())
        .await
        .unwrap()
        .unwrap();
    assert!(
        exit.iter().any(|event| matches!(
            event.frame,
            ServerFrame::ProcessExited {
                status: ProcessExitStatus::Signaled,
                exit_code: 137,
                ..
            }
        )),
        "{exit:?}"
    );
    assert!(
        !exit
            .iter()
            .any(|event| matches!(event.frame, ServerFrame::Stderr { .. })),
        "{exit:?}"
    );
    h.client
        .delete_sandbox(&sbx, "docker-delete", BUDGET)
        .await
        .unwrap();
}
