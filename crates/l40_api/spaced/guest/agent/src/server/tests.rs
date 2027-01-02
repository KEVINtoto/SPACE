use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use pplx_space_net_common::NetworkPolicy;
use pplx_space_spaced_guest_protocol::{
    proto::{
        bridge_guest::desktop_ui_client::DesktopUiClient,
        operations::{
            GetUiStatusRequest, ObserveUiRequest, UiFrameHeader, UiSource, observe_ui_part,
        },
    },
    ui_frame,
};
use pplx_space_spaced_guest_ui_model::{
    BrowserAction, BrowserActionRequest, BrowserActionResponse, ComputerAction,
    ComputerActionRequest, ComputerActionResponse, ComputerResult, FrameCaptureOptions,
    FrameFenceMode, FrameToken, MouseButton, ToolError, ToolErrorCode,
};
use sha2::{Digest, Sha256};
use tokio::{net::UnixStream, sync::Notify};
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint};
use uuid::Uuid;

use super::*;
use crate::{
    actions::{Cancellation, ReceiptLookup},
    browser::BrowserBackend,
    computer::{ActiveWindow, ComputerBackend, FrameBounds, History, RawFrame, X11Backend},
    egress_proxy::EgressProxy,
};

fn frame(target: bool, remote: bool, window: u32) -> RawFrame {
    let width = 200;
    let height = 160;
    let mut rgb = vec![0; width * height * 3];
    for y in 0..40 {
        for x in 0..40 {
            if target {
                rgb[(y * width + x) * 3] = 255;
            }
            if remote {
                rgb[((y + 100) * width + x + 150) * 3] = 255;
            }
        }
    }
    RawFrame {
        width: width as u32,
        height: height as u32,
        rgb,
        active: Some(ActiveWindow {
            id: window,
            title: "Synthetic window".to_owned(),
            bounds: FrameBounds {
                x: 0,
                y: 0,
                width: 200,
                height: 160,
            },
        }),
    }
}

fn wide_frame() -> RawFrame {
    let width = 512usize;
    let height = 512usize;
    let mut rgb = vec![0; width * height * 3];
    for (index, byte) in rgb.iter_mut().enumerate() {
        *byte = u8::try_from(index % 251).expect("pattern fits in u8");
    }
    RawFrame {
        width: u32::try_from(width).expect("width"),
        height: u32::try_from(height).expect("height"),
        rgb,
        active: Some(ActiveWindow {
            id: 1,
            title: "Synthetic window".to_owned(),
            bounds: FrameBounds {
                x: 0,
                y: 0,
                width: 512,
                height: 512,
            },
        }),
    }
}

fn current_uid() -> u32 {
    nix::unistd::Uid::current().as_raw()
}

async fn connect_uds(socket_path: std::path::PathBuf) -> DesktopUiClient<Channel> {
    let channel = Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(tower::service_fn(move |_| {
            let path = socket_path.clone();
            async move {
                let stream = UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .expect("connect to temporary UI socket");
    DesktopUiClient::new(channel)
}

async fn collect_png(
    client: &mut DesktopUiClient<Channel>,
    desktop_generation: u64,
) -> (UiFrameHeader, Vec<u8>) {
    let mut stream = client
        .observe_ui(ObserveUiRequest {
            source: UiSource::Computer as i32,
            max_bytes: (4 * 1024 * 1024) as u32,
            desktop_generation,
        })
        .await
        .expect("ObserveUi")
        .into_inner();

    let first = stream
        .message()
        .await
        .expect("header message")
        .expect("ObserveUi stream is not empty");
    let header = match first.part {
        Some(observe_ui_part::Part::Header(header)) => header,
        other => panic!("first ObserveUi item must be header, got {other:?}"),
    };

    let mut received = 0u32;
    let mut png = Vec::new();
    while let Some(part) = stream.message().await.expect("chunk message") {
        let chunk = match part.part {
            Some(observe_ui_part::Part::Chunk(chunk)) => chunk,
            other => panic!("expected chunk after header, got {other:?}"),
        };
        received = ui_frame::advance(received, header.total_bytes, chunk.offset, chunk.data.len())
            .expect("chunk advances the PNG stream");
        png.extend_from_slice(&chunk.data);
    }
    assert_eq!(received, header.total_bytes);
    (header, png)
}

#[tokio::test]
async fn observe_static_frame_over_temp_uds() {
    // Step 1: keep the temporary directory alive until the test ends.
    let directory = tempfile::tempdir().expect("temp dir");
    let socket_path = directory.path().join("agent-ui.sock");

    let static_frame = frame(false, false, 1);
    let expected_png = static_frame
        .encode_png(4 * 1024 * 1024)
        .expect("encode synthetic PNG");
    let service = AgentUiService::with_static_frame(static_frame, current_uid());

    // Step 2: bind the listener before starting the service task.
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind temp UDS");
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(serve_unix(listener, service.clone(), shutdown.clone()));
    let mut client = connect_uds(socket_path.clone()).await;

    // Step 3: one ObserveUi; header first, then advance every chunk.
    let (header, png) = collect_png(&mut client, 12).await;
    assert_eq!(header.width, 200);
    assert_eq!(header.height, 160);
    assert_eq!(header.total_bytes as usize, expected_png.len());
    assert_eq!(header.sha256, Sha256::digest(&expected_png).as_slice());
    assert_eq!(png, expected_png);
    header
        .frame_id
        .parse::<FrameToken>()
        .expect("synthetic ObserveUi frame_id is a FrameToken");

    // Step 4: a PNG that spans more than three 64 KiB chunks.
    let large = wide_frame();
    let large_png = large
        .encode_png(4 * 1024 * 1024)
        .expect("encode large synthetic PNG");
    assert!(
        large_png.len() > 3 * CHUNK_BYTES,
        "large PNG must span more than three chunks, got {} bytes",
        large_png.len()
    );
    service.replace_frame(large).await;

    let mut partial = client
        .observe_ui(ObserveUiRequest {
            source: UiSource::Computer as i32,
            max_bytes: (4 * 1024 * 1024) as u32,
            desktop_generation: 12,
        })
        .await
        .expect("partial ObserveUi")
        .into_inner();
    let first = partial
        .message()
        .await
        .expect("partial header")
        .expect("partial stream is not empty");
    assert!(matches!(first.part, Some(observe_ui_part::Part::Header(_))));
    let chunk = partial
        .message()
        .await
        .expect("first chunk")
        .expect("partial stream has a chunk");
    assert!(matches!(chunk.part, Some(observe_ui_part::Part::Chunk(_))));
    drop(partial);
    drop(client);

    tokio::time::timeout(Duration::from_secs(2), service.wait_for_producers())
        .await
        .expect("producer task ends after the client drops the stream");

    let mut client = connect_uds(socket_path).await;
    let (header, png) = collect_png(&mut client, 12).await;
    assert_eq!(header.total_bytes as usize, large_png.len());
    assert_eq!(header.sha256, Sha256::digest(&large_png).as_slice());
    assert_eq!(png, large_png);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server task ends")
        .expect("server join")
        .expect("server serve");
    drop(directory);
}

#[tokio::test]
#[ignore = "requires a disposable Xvfb display and Xauthority"]
async fn observe_x11_frame_over_temp_uds() {
    let display = std::env::var("AGENT_TEST_X11_DISPLAY").expect("fixture display");
    let xauthority =
        PathBuf::from(std::env::var_os("AGENT_TEST_X11_AUTHORITY").expect("fixture Xauthority"));
    let shutdown = CancellationToken::new();
    let backend = Arc::new(
        X11Backend::spawn(display, xauthority, 701, shutdown.clone()).expect("spawn X11 backend"),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !backend.ready() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("X11 backend became ready");

    let directory = tempfile::tempdir().expect("temp dir");
    let socket_path = directory.path().join("agent-ui.sock");
    let service = AgentUiService::with_x11(Arc::clone(&backend), current_uid());
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind temp UDS");
    let server = tokio::spawn(serve_unix(listener, service.clone(), shutdown.clone()));
    let mut client = connect_uds(socket_path).await;

    let (header, png) = collect_png(&mut client, 12).await;
    let captured = backend
        .capture_observe()
        .await
        .expect("independent computer capture");
    let expected_png = captured
        .frame
        .encode_png(4 * 1024 * 1024)
        .expect("encode captured PNG");
    assert_eq!(header.width, captured.frame.width);
    assert_eq!(header.height, captured.frame.height);
    assert_eq!(header.total_bytes as usize, expected_png.len());
    assert_eq!(header.sha256, Sha256::digest(&expected_png).as_slice());
    assert_eq!(png, expected_png);
    header
        .frame_id
        .parse::<FrameToken>()
        .expect("X11 ObserveUi frame_id is a FrameToken");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server task ends")
        .expect("server join")
        .expect("server serve");
    drop(directory);
}

#[derive(Default)]
struct BackendTrace {
    entered: AtomicUsize,
    active: AtomicUsize,
    max_active: AtomicUsize,
    release: Notify,
}

impl BackendTrace {
    fn enter(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct FakeComputer {
    trace: Arc<BackendTrace>,
    hold: bool,
}

struct FakeBrowser {
    trace: Arc<BackendTrace>,
    hold: bool,
}

#[async_trait::async_trait]
impl ComputerBackend for FakeComputer {
    fn ready(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _request: ComputerActionRequest,
        cancel: CancellationToken,
    ) -> Result<ComputerActionResponse, ToolError> {
        let released = self.trace.release.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        self.trace.enter();
        if self.hold {
            tokio::select! {
                _ = released => {}
                _ = cancel.cancelled() => {
                    self.trace.leave();
                    return Err(crate::error(ToolErrorCode::Cancelled, "cancelled"));
                }
            }
        }
        self.trace.leave();
        Ok(ComputerActionResponse {
            result: ComputerResult::default(),
            frames: Vec::new(),
        })
    }
}

#[async_trait::async_trait]
impl BrowserBackend for FakeBrowser {
    async fn health(&self) -> Result<(), ToolError> {
        Ok(())
    }

    async fn execute(
        &self,
        _request: BrowserActionRequest,
        cancel: CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        let released = self.trace.release.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        self.trace.enter();
        if self.hold {
            tokio::select! {
                _ = released => {}
                _ = cancel.cancelled() => {
                    self.trace.leave();
                    return Err(crate::error(ToolErrorCode::Cancelled, "cancelled"));
                }
            }
        }
        self.trace.leave();
        Ok(BrowserActionResponse {
            context_id: None,
            page_id: None,
            result: serde_json::Value::Null,
            artifacts: Vec::new(),
        })
    }

    async fn release_held_keys(&self) -> Result<(), ToolError> {
        Ok(())
    }
}

fn computer_click(boot_id: Uuid) -> ComputerActionRequest {
    ComputerActionRequest {
        action_id: Uuid::now_v7(),
        boot_id,
        expected_frame_id: None,
        frame_fence: FrameFenceMode::None,
        capture: FrameCaptureOptions::None,
        settle_timeout_ms: 1500,
        interval_ms: 100,
        max_frames: 5,
        max_frame_bytes: 1024 * 1024,
        timeout_ms: 4500,
        action: ComputerAction::Click {
            x: 1,
            y: 1,
            button: MouseButton::Left,
        },
    }
}

fn browser_click(boot_id: Uuid) -> BrowserActionRequest {
    BrowserActionRequest {
        action_id: Uuid::now_v7(),
        boot_id,
        policy_version: "one".into(),
        context_id: None,
        page_id: None,
        timeout_ms: 15_000,
        action: BrowserAction::Click {
            selector: "#submit".into(),
        },
    }
}

fn service_with_backends(
    computer: Arc<dyn ComputerBackend>,
    browser: Arc<dyn BrowserBackend>,
    egress: EgressProxy,
) -> AgentUiService {
    AgentUiService::new(
        ObserveBackend::Synthetic(Box::new(SyntheticDesktop {
            frame: Mutex::new(frame(false, false, 1)),
            history: Mutex::new(History::new(SYNTHETIC_EPOCH)),
        })),
        computer,
        browser,
        None,
        egress,
        current_uid(),
    )
}

async fn wait_entered(trace: &BackendTrace, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if trace.entered.load(Ordering::SeqCst) >= count {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("backend entered");
}

#[tokio::test]
async fn reconnect_keeps_the_same_boot_id() {
    let directory = tempfile::tempdir().expect("temp dir");
    let socket_path = directory.path().join("agent-ui.sock");
    let egress = EgressProxy::new("").unwrap();
    let service = service_with_backends(
        Arc::new(FakeComputer {
            trace: Arc::new(BackendTrace::default()),
            hold: false,
        }),
        Arc::new(FakeBrowser {
            trace: Arc::new(BackendTrace::default()),
            hold: false,
        }),
        egress,
    );
    let boot = service.boot_id();
    assert!(!boot.is_nil());
    assert!(!service.has_default_browser_context());

    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind temp UDS");
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(serve_unix(listener, service.clone(), shutdown.clone()));

    let mut first = connect_uds(socket_path.clone()).await;
    let first_status = first
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect("first status")
        .into_inner();
    drop(first);

    let mut second = connect_uds(socket_path).await;
    let second_status = second
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect("second status")
        .into_inner();

    assert_eq!(first_status.boot_uuid, boot.to_string());
    assert_eq!(second_status.boot_uuid, first_status.boot_uuid);
    assert!(!first_status.boot_uuid.is_empty());

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server task ends")
        .expect("server join")
        .expect("server serve");
}

#[tokio::test]
async fn writes_stay_denied_until_shared_policy_is_installed() {
    let computer_trace = Arc::new(BackendTrace::default());
    let browser_trace = Arc::new(BackendTrace::default());
    let egress = EgressProxy::new("").unwrap();
    let service = service_with_backends(
        Arc::new(FakeComputer {
            trace: Arc::clone(&computer_trace),
            hold: false,
        }),
        Arc::new(FakeBrowser {
            trace: Arc::clone(&browser_trace),
            hold: false,
        }),
        egress,
    );
    let shutdown = CancellationToken::new();
    let boot = service.boot_id();
    assert!(service.egress().policy_version().is_none());

    let computer = service
        .execute_computer(computer_click(boot), &shutdown)
        .await
        .unwrap_err();
    let browser = service
        .execute_browser(browser_click(boot), &shutdown)
        .await
        .unwrap_err();
    assert_eq!(computer.code, ToolErrorCode::PolicyDenied);
    assert_eq!(browser.code, ToolErrorCode::PolicyDenied);
    assert_eq!(computer_trace.entered.load(Ordering::SeqCst), 0);
    assert_eq!(browser_trace.entered.load(Ordering::SeqCst), 0);

    service
        .install_policy("one".into(), NetworkPolicy::deny_all())
        .await
        .unwrap();
    assert_eq!(service.egress().policy_version().as_deref(), Some("one"));
    service
        .execute_computer(computer_click(boot), &shutdown)
        .await
        .unwrap();
    service
        .execute_browser(browser_click(boot), &shutdown)
        .await
        .unwrap();
    assert_eq!(computer_trace.entered.load(Ordering::SeqCst), 1);
    assert_eq!(browser_trace.entered.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_computer_and_browser_writes_do_not_overlap() {
    let shared = Arc::new(BackendTrace::default());
    let egress = EgressProxy::new("").unwrap();
    let service = service_with_backends(
        Arc::new(FakeComputer {
            trace: Arc::clone(&shared),
            hold: true,
        }),
        Arc::new(FakeBrowser {
            trace: Arc::clone(&shared),
            hold: true,
        }),
        egress,
    );
    service
        .install_policy("one".into(), NetworkPolicy::deny_all())
        .await
        .unwrap();

    let shutdown = CancellationToken::new();
    let boot = service.boot_id();
    let computer_request = computer_click(boot);
    let computer_id = computer_request.action_id;
    let browser_request = browser_click(boot);

    let computer_service = service.clone();
    let computer_shutdown = shutdown.clone();
    let computer_task = tokio::spawn(async move {
        computer_service
            .execute_computer(computer_request, &computer_shutdown)
            .await
    });
    wait_entered(&shared, 1).await;
    assert_eq!(shared.active.load(Ordering::SeqCst), 1);

    let browser_service = service.clone();
    let browser_shutdown = shutdown.clone();
    let browser_task = tokio::spawn(async move {
        browser_service
            .execute_browser(browser_request, &browser_shutdown)
            .await
    });

    tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            if shared.entered.load(Ordering::SeqCst) > 1 {
                panic!("browser entered while computer still held the desktop");
            }
            if matches!(service.lookup(computer_id), ReceiptLookup::Running) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("lookup stayed responsive while the desktop lock was held");

    assert_eq!(shared.entered.load(Ordering::SeqCst), 1);
    shared.release.notify_waiters();
    computer_task.await.unwrap().unwrap();

    wait_entered(&shared, 2).await;
    shared.release.notify_waiters();
    browser_task.await.unwrap().unwrap();

    assert_eq!(shared.max_active.load(Ordering::SeqCst), 1);
    assert_eq!(shared.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancel_does_not_take_the_desktop_lock() {
    let shared = Arc::new(BackendTrace::default());
    let egress = EgressProxy::new("").unwrap();
    let service = service_with_backends(
        Arc::new(FakeComputer {
            trace: Arc::clone(&shared),
            hold: true,
        }),
        Arc::new(FakeBrowser {
            trace: Arc::new(BackendTrace::default()),
            hold: false,
        }),
        egress,
    );
    service
        .install_policy("one".into(), NetworkPolicy::deny_all())
        .await
        .unwrap();

    let shutdown = CancellationToken::new();
    let boot = service.boot_id();
    let computer_request = computer_click(boot);
    let computer_id = computer_request.action_id;

    let computer_service = service.clone();
    let computer_shutdown = shutdown.clone();
    let computer_task = tokio::spawn(async move {
        computer_service
            .execute_computer(computer_request, &computer_shutdown)
            .await
    });
    wait_entered(&shared, 1).await;
    assert_eq!(shared.active.load(Ordering::SeqCst), 1);

    let cancelled = tokio::time::timeout(Duration::from_millis(200), async {
        service.cancel(computer_id)
    })
    .await
    .expect("cancel stayed responsive while the desktop lock was held")
    .unwrap_or_else(|_| panic!("cancel accepted"));
    assert!(matches!(cancelled, Cancellation::Wait(_)));
    assert_eq!(shared.entered.load(Ordering::SeqCst), 1);

    let outcome = tokio::time::timeout(Duration::from_secs(2), computer_task)
        .await
        .expect("cancelled computer write finished")
        .expect("computer join")
        .unwrap_err();
    assert_eq!(outcome.code, ToolErrorCode::Cancelled);
    assert_eq!(shared.entered.load(Ordering::SeqCst), 1);
    assert_eq!(shared.active.load(Ordering::SeqCst), 0);
}

async fn serve_static(
    allowed_uid: u32,
) -> (
    tempfile::TempDir,
    PathBuf,
    CancellationToken,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    let directory = tempfile::tempdir().expect("temp dir");
    let socket_path = directory.path().join("agent-ui.sock");
    let service = AgentUiService::with_static_frame(frame(false, false, 1), allowed_uid);
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind temp UDS");
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(serve_unix(listener, service, shutdown.clone()));
    (directory, socket_path, shutdown, server)
}

async fn stop_server(
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server task ends")
        .expect("server join")
        .expect("server serve");
}

#[tokio::test]
async fn current_uid_can_read_status_over_temp_uds() {
    let (_directory, socket_path, shutdown, server) = serve_static(current_uid()).await;
    let mut client = connect_uds(socket_path).await;
    client
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect("current uid is allowed");
    stop_server(shutdown, server).await;
}

#[tokio::test]
async fn mismatched_peer_uid_is_denied() {
    let denied_uid = current_uid().saturating_add(1);
    let (_directory, socket_path, shutdown, server) = serve_static(denied_uid).await;
    let mut client = connect_uds(socket_path).await;
    let error = client
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect_err("mismatched uid must fail");
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    stop_server(shutdown, server).await;
}

#[tokio::test]
async fn production_peer_policy_rejects_a_non_root_caller() {
    if !pplx_space_test_env::unprivileged_or_skip(
        "prove a non-root peer cannot call the root-only UI socket",
    ) {
        return;
    }
    let (_directory, socket_path, shutdown, server) =
        serve_static(crate::PRODUCTION_ALLOWED_UID).await;
    let mut client = connect_uds(socket_path).await;
    let error = client
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect_err("non-root peer must fail when only uid 0 is allowed");
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    stop_server(shutdown, server).await;
}
