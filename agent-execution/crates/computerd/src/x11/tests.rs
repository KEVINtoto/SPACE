use std::io::Cursor;

use agent_sandbox_protocol::{
    ComputerAction, FrameCaptureOptions, FrameFenceMode,
    computer::{ComputerTypeMode, Point},
    guest::{ActionOutcome, ActionReceipt, GUEST_TOKEN_HEADER},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{StatusCode, header},
};
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt;
use uuid::Uuid;
use x11rb::protocol::{
    Event,
    xproto::{
        ChangeWindowAttributesAux, CreateGCAux, CreateWindowAux, EventMask, InputFocus, Rectangle,
        WindowClass,
    },
};
use xkeysym::key;

use super::{input::Keyboard, *};
use crate::server;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const LIMIT: Duration = Duration::from_secs(5);

fn action(boot_id: Uuid, action: ComputerAction) -> ComputerActionRequest {
    ComputerActionRequest {
        action_id: Uuid::now_v7(),
        boot_id,
        expected_frame_id: None,
        frame_fence: FrameFenceMode::Smart,
        capture: FrameCaptureOptions::None,
        settle_timeout_ms: 1500,
        interval_ms: 100,
        max_frames: 5,
        max_frame_bytes: 1024 * 1024,
        timeout_ms: 4500,
        action,
    }
}

async fn send(
    router: &Router,
    method: &str,
    route: &str,
    body: Option<&ComputerActionRequest>,
    token: bool,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder()
        .method(method)
        .uri(route)
        .header(header::CONTENT_TYPE, "application/json");
    if token {
        request = request.header(GUEST_TOKEN_HEADER, TOKEN);
    }
    let body = body.map_or_else(Body::empty, |request| {
        Body::from(serde_json::to_vec(request).unwrap())
    });
    let response = timeout(LIMIT, router.clone().oneshot(request.body(body).unwrap()))
        .await
        .unwrap()
        .unwrap();
    (
        response.status(),
        to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
}

async fn execute(
    router: &Router,
    request: &ComputerActionRequest,
) -> (StatusCode, ActionReceipt<ComputerActionResponse>) {
    let (status, bytes) = send(router, "POST", "/v1/computer/action", Some(request), true).await;
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&bytes))),
    )
}

async fn ready(backend: &X11Backend) {
    timeout(LIMIT, async {
        while !backend.ready() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable Xvfb display and Xauthority"]
async fn xvfb_fences_input_and_serves_clipboard_and_cancel_receipts() {
    let display = std::env::var("AGENT_TEST_X11_DISPLAY").expect("fixture display");
    let xauthority =
        PathBuf::from(std::env::var_os("AGENT_TEST_X11_AUTHORITY").expect("fixture Xauthority"));
    let shutdown = CancellationToken::new();
    let backend = Arc::new(
        X11Backend::spawn(display.clone(), xauthority.clone(), 701, shutdown.clone()).unwrap(),
    );
    ready(&backend).await;
    let desktop = Desktop::connect(&LocalDisplay::parse(&display).unwrap(), &xauthority).unwrap();
    let window = desktop.conn.generate_id().unwrap();
    desktop
        .conn
        .create_window(
            0,
            window,
            desktop.root,
            20,
            20,
            150,
            120,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixel(0x00ff_0000)
                .event_mask(EventMask::KEY_PRESS),
        )
        .unwrap()
        .check()
        .unwrap();
    desktop.conn.map_window(window).unwrap().check().unwrap();
    desktop
        .conn
        .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("guest.token");
    let boot = Uuid::now_v7();
    let router = server::router(
        backend.clone(),
        boot,
        token.clone(),
        shutdown.clone(),
        TaskTracker::new(),
    );
    assert_eq!(
        send(&router, "GET", "/healthz", None, false).await.0,
        StatusCode::OK
    );
    assert_eq!(
        send(&router, "GET", "/v1/auth/verify", None, false).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    fs::write(token, TOKEN).unwrap();
    assert_eq!(
        send(&router, "GET", "/v1/auth/verify", None, false).await.0,
        StatusCode::UNAUTHORIZED
    );

    let (_, seen) = execute(&router, &action(boot, ComputerAction::Observe)).await;
    let ActionOutcome::Succeeded { response } = seen.outcome else {
        panic!("observe failed")
    };
    let frame = &response.frames[0];
    assert_eq!(frame.active_window.as_ref().unwrap().id, window);
    use base64::{Engine, engine::general_purpose::STANDARD};
    let png = STANDARD.decode(&frame.data_base64).unwrap();
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut pixels).unwrap();
    let offset = ((30 * frame.width + 30) * 3) as usize;
    assert_eq!(&pixels[offset..offset + 3], &[255, 0, 0]);

    let mut click = action(
        boot,
        ComputerAction::Click {
            x: 40,
            y: 30,
            button: Default::default(),
        },
    );
    let position = || {
        let ptr = desktop
            .conn
            .query_pointer(desktop.root)
            .unwrap()
            .reply()
            .unwrap();
        (ptr.root_x, ptr.root_y)
    };
    let before = position();
    let (status, blocked) = execute(&router, &click).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(matches!(blocked.outcome, ActionOutcome::Failed { error }
        if error.code == ToolErrorCode::StaleFrame && error.details["reason"] == "missing_baseline"));
    assert_eq!(position(), before);
    click.action_id = Uuid::now_v7();
    click.expected_frame_id = response.result.frame_id;
    click.capture = FrameCaptureOptions::BeforeAndAfter;
    let (status, clicked) = execute(&router, &click).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(position(), (40, 30));
    assert!(
        matches!(clicked.outcome, ActionOutcome::Succeeded { response }
        if response.frames.len() == 2 && response.result.settled == Some(true))
    );

    let mut chord = action(
        boot,
        ComputerAction::KeyCombo {
            key: "Mod+a".into(),
            repeat: 1,
            hold_ms: 4000,
        },
    );
    chord.frame_fence = FrameFenceMode::None;
    let execution = tokio::spawn({
        let router = router.clone();
        let chord = chord.clone();
        async move { execute(&router, &chord).await }
    });
    let code = Keyboard::load(&desktop)
        .unwrap()
        .lookup(key::Control_L, 0)
        .unwrap();
    let is_down = || {
        desktop.conn.query_keymap().unwrap().reply().unwrap().keys[usize::from(code / 8)]
            & (1 << (code % 8))
            != 0
    };
    timeout(LIMIT, async {
        while !is_down() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (_, receipt) = send(
        &router,
        "POST",
        &format!("/v1/actions/{}:cancel", chord.action_id),
        None,
        true,
    )
    .await;
    let receipt: ActionReceipt<ComputerActionResponse> = serde_json::from_slice(&receipt).unwrap();
    assert!(matches!(receipt.outcome, ActionOutcome::Failed { error }
        if error.code == ToolErrorCode::Cancelled));
    assert!(!is_down());
    execution.await.unwrap();

    let text = "测试🙂\n".repeat(9000);
    let mut write = action(boot, ComputerAction::ClipboardWrite { text: text.clone() });
    write.frame_fence = FrameFenceMode::None;
    assert_eq!(execute(&router, &write).await.0, StatusCode::OK);
    let reader_shutdown = CancellationToken::new();
    let reader = X11Backend::spawn(display, xauthority, 702, reader_shutdown.clone()).unwrap();
    ready(&reader).await;
    let received = reader
        .execute(
            action(boot, ComputerAction::ClipboardRead),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(received.result.clipboard.as_deref(), Some(text.as_str()));

    let mut paste = action(
        boot,
        ComputerAction::Type {
            text: "中文🙂".into(),
            mode: ComputerTypeMode::Auto,
            delay_ms: 400,
            paste_shortcut: None,
            restore_clipboard: true,
        },
    );
    paste.frame_fence = FrameFenceMode::None;
    while desktop.conn.poll_for_event().unwrap().is_some() {}
    let v = Keyboard::load(&desktop).unwrap().lookup(key::v, 0).unwrap();
    let receive_paste = async {
        timeout(LIMIT, async {
            loop {
                if let Some(Event::KeyPress(event)) = desktop.conn.poll_for_event().unwrap()
                    && event.detail == v
                {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
            reader
                .execute(
                    action(boot, ComputerAction::ClipboardRead),
                    CancellationToken::new(),
                )
                .await
                .unwrap()
        })
        .await
        .unwrap()
    };
    let ((status, _), pasted) = tokio::join!(execute(&router, &paste), receive_paste);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pasted.result.clipboard.as_deref(), Some("中文🙂"));
    let restored = reader
        .execute(
            action(boot, ComputerAction::ClipboardRead),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(restored.result.clipboard.as_deref(), Some(text.as_str()));

    // A replacement daemon has a different frame generation.
    let mut drag = action(
        boot,
        ComputerAction::Drag {
            from: Point { x: 40, y: 30 },
            to: Point { x: 90, y: 50 },
            button: Default::default(),
        },
    );
    drag.expected_frame_id = response.result.frame_id;
    let stale = reader
        .execute(drag.clone(), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(stale.details["reason"], "generation_mismatch");
    assert_eq!(position(), (40, 30));

    desktop
        .conn
        .change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_MOTION),
        )
        .unwrap()
        .check()
        .unwrap();
    let gc = desktop.conn.generate_id().unwrap();
    desktop
        .conn
        .create_gc(gc, window, &CreateGCAux::new().foreground(0x0000_ff00))
        .unwrap()
        .check()
        .unwrap();
    let drawing_finished = CancellationToken::new();
    let redraw = async {
        loop {
            if let Some(Event::MotionNotify(event)) = desktop.conn.poll_for_event().unwrap() {
                desktop
                    .conn
                    .poly_fill_rectangle(
                        window,
                        gc,
                        &[Rectangle {
                            x: 0,
                            y: 0,
                            width: event.event_x as u16,
                            height: 120,
                        }],
                    )
                    .unwrap()
                    .check()
                    .unwrap();
            }
            tokio::select! {
                _ = drawing_finished.cancelled() => break,
                _ = sleep(Duration::from_millis(4)) => {},
            }
        }
    };
    drag.frame_fence = FrameFenceMode::None;
    drag.capture = FrameCaptureOptions::Keyframes;
    let run_drag = async {
        let result = execute(&router, &drag).await;
        drawing_finished.cancel();
        result
    };
    let ((status, sequence), ()) = tokio::join!(run_drag, redraw);
    assert_eq!(status, StatusCode::OK);
    assert!(
        matches!(sequence.outcome, ActionOutcome::Succeeded { response }
        if response.frames.len() >= 3 && response.frames.len() <= 5)
    );
    assert_eq!(position(), (90, 50));

    reader_shutdown.cancel();
    timeout(LIMIT, reader.wait_stopped()).await.unwrap();
    shutdown.cancel();
    timeout(LIMIT, backend.wait_stopped()).await.unwrap();
}
