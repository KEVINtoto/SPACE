use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use pplx_space_spaced_guest_protocol::proto::{
    bridge_guest::desktop_ui_client::DesktopUiClient, operations::GetUiStatusRequest,
};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint};

use super::*;
use crate::computer::{ActiveWindow, FrameBounds, RawFrame};

fn current_uid() -> u32 {
    nix::unistd::Uid::current().as_raw()
}

fn tiny_frame() -> RawFrame {
    RawFrame {
        width: 1,
        height: 1,
        rgb: vec![0, 0, 0],
        active: Some(ActiveWindow {
            id: 1,
            title: "Synthetic window".to_owned(),
            bounds: FrameBounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
        }),
    }
}

fn test_config(root: &Path) -> AgentUiRunConfig {
    let runtime_dir = root.join("runtime");
    fs::create_dir(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let init_stamp = root.join("ready");
    fs::write(&init_stamp, b"").unwrap();
    AgentUiRunConfig {
        socket_path: runtime_dir.join("agent-ui.sock"),
        runtime_dir,
        init_stamp,
        allowed_uid: current_uid(),
        display: ":99".into(),
        xauthority: root.join("Xauthority"),
        cdp_endpoint: "127.0.0.1:9222".parse().unwrap(),
        chromium_uid: Some(current_uid().max(1)),
        download_dir: root.join("downloads"),
        origins_dir: root.join("origins"),
        proxy_bind: "127.0.0.1:0".parse().unwrap(),
        require_agentui_user: false,
    }
}

async fn wait_for_socket(path: &Path) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if path.exists() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ui socket appears");
}

async fn connect_uds(socket_path: PathBuf) -> DesktopUiClient<Channel> {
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

#[test]
fn production_config_keeps_the_private_socket_and_root_peer() {
    let config = AgentUiRunConfig::production();
    assert_eq!(config.socket_path, PathBuf::from(PRODUCTION_SOCKET_PATH));
    assert_eq!(config.allowed_uid, PRODUCTION_ALLOWED_UID);
    assert!(config.require_agentui_user);
    assert_eq!(config.proxy_bind, CHROMIUM_PROXY_ADDR.parse().unwrap());
}

#[test]
fn cdp_endpoint_accepts_only_literal_loopback_http() {
    parse_cdp_endpoint("http://127.0.0.1:9222").expect("literal loopback CDP URL");
    for url in [
        "http://localhost:9222",
        "https://127.0.0.1:9222",
        "http://127.0.0.1:9222/json",
        "http://user@127.0.0.1:9222",
        "http://127.0.0.1",
    ] {
        parse_cdp_endpoint(url).expect_err(&format!("{url} must be rejected"));
    }
}

#[tokio::test]
async fn invalid_init_stamp_refuses_to_bind() {
    let directory = tempfile::tempdir().unwrap();
    let missing = {
        let mut config = test_config(directory.path());
        config.init_stamp = directory.path().join("missing-ready");
        config
    };
    let error = run_synthetic(missing.clone(), tiny_frame(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, AgentUiRunError::InitStamp));
    assert!(!missing.socket_path.exists());

    let as_dir = tempfile::tempdir().unwrap();
    let directory_stamp = test_config(as_dir.path());
    fs::remove_file(&directory_stamp.init_stamp).unwrap();
    fs::create_dir(&directory_stamp.init_stamp).unwrap();
    let error = run_synthetic(
        directory_stamp.clone(),
        tiny_frame(),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, AgentUiRunError::InitStamp));
    assert!(!directory_stamp.socket_path.exists());

    let as_link = tempfile::tempdir().unwrap();
    let symlink_stamp = test_config(as_link.path());
    let target = as_link.path().join("stamp-target");
    fs::write(&target, b"").unwrap();
    fs::remove_file(&symlink_stamp.init_stamp).unwrap();
    std::os::unix::fs::symlink(&target, &symlink_stamp.init_stamp).unwrap();
    let error = run_synthetic(
        symlink_stamp.clone(),
        tiny_frame(),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, AgentUiRunError::InitStamp));
    assert!(!symlink_stamp.socket_path.exists());
}

#[tokio::test]
async fn runtime_directory_must_be_private() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    fs::set_permissions(&config.runtime_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let error = run_synthetic(config, tiny_frame(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, AgentUiRunError::RuntimeDirectory));
}

#[tokio::test]
async fn synthetic_run_binds_a_private_socket_and_cleans_up() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let socket_path = config.socket_path.clone();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(run_synthetic(config, tiny_frame(), shutdown.clone()));
    wait_for_socket(&socket_path).await;

    let mode = fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let mut client = connect_uds(socket_path.clone()).await;
    client
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect("injected uid can call GetUiStatus");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("run ends")
        .expect("join")
        .expect("run");
    assert!(!socket_path.exists());
}

#[tokio::test]
async fn live_socket_cannot_be_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let socket_path = config.socket_path.clone();
    let shutdown = CancellationToken::new();
    let first = tokio::spawn(run_synthetic(
        config.clone(),
        tiny_frame(),
        shutdown.clone(),
    ));
    wait_for_socket(&socket_path).await;

    let error = run_synthetic(config, tiny_frame(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, AgentUiRunError::SocketBusy));

    let mut client = connect_uds(socket_path).await;
    client
        .get_ui_status(GetUiStatusRequest {})
        .await
        .expect("first listener stays available");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .expect("run ends")
        .expect("join")
        .expect("run");
}
