use std::{path::PathBuf, sync::Arc, time::Duration};

use pplx_space_spaced_guest_protocol::{
    proto::{
        bridge_guest::desktop_ui_client::DesktopUiClient,
        operations::{ObserveUiRequest, UiFrameHeader, UiSource, observe_ui_part},
    },
    ui_frame,
};
use pplx_space_spaced_guest_ui_model::FrameToken;
use sha2::{Digest, Sha256};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint};

use super::*;
use crate::computer::{ActiveWindow, ComputerBackend, FrameBounds, RawFrame, X11Backend};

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
