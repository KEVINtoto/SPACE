use std::{
    net::SocketAddr,
    path::Path,
    process::{Child, Command, Stdio},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

fn config(endpoint: SocketAddrV4) -> CdpConfig {
    CdpConfig {
        endpoint,
        chromium_uid: 1000,
        download_dir: std::env::temp_dir(),
        origins_dir: std::env::temp_dir(),
    }
}

#[test]
fn reject_no_ipv4_loopback() {
    for endpoint in [
        SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 9222),
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 9222),
    ] {
        let error = CdpBrowser::new(config(endpoint)).err().unwrap();
        assert_eq!(error.code, ToolErrorCode::InvalidInput);
    }

    CdpBrowser::new(config(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9222)))
        .expect("loopback CDP endpoint");
}

async fn serve_fixture(listener: TcpListener) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            break;
        };
        tokio::spawn(async move {
            let mut buf = vec![0; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]);
            let (headers, body) = if request.starts_with("GET /file ") {
                (
                    "Content-Type: text/plain\r\nContent-Disposition: attachment; filename=fixture.txt\r\n",
                    "fixture file",
                )
            } else {
                (
                    "Content-Type: text/html\r\n",
                    "<!doctype html><title>Agent fixture</title><h1>Agent fixture</h1>",
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
    }
}

#[tokio::test]
#[ignore = "requires an isolated local Chromium process set in AGENT_TEST_CHROMIUM"]
async fn chromium_contexts_frontend_input_storage_download_and_reattach() {
    let binary = std::env::var_os("AGENT_TEST_CHROMIUM")
        .expect("set AGENT_TEST_CHROMIUM to the Chromium executable");
    let fixture = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", fixture.local_addr().unwrap());
    let fixture_server = tokio::spawn(serve_fixture(fixture));

    let profile = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let mut command = Command::new(binary);
    command
        .args([
            "--headless=new",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-domain-reliability",
            "--disable-default-apps",
            "--disable-sync",
            "--no-proxy-server",
            "--no-default-browser-check",
            "--disable-breakpad",
            "--disable-crash-reporter",
        ])
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = TestProcess(command.spawn().unwrap());
    let endpoint = time::timeout(Duration::from_secs(15), async {
        let file = profile.path().join("DevToolsActivePort");
        loop {
            if let Ok(info) = tokio::fs::read_to_string(&file).await
                && let Some(port) = info.lines().next().and_then(|line| line.parse().ok())
            {
                return SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            }
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Chromium published its temporary debugging port");

    let origins = tempfile::tempdir().unwrap();
    let browser = fixture_browser(endpoint, staging.path(), origins.path()).await;
    let a = act(
        &browser,
        None,
        BrowserAction::CreateContext {
            viewport: Some(Viewport {
                width: 640,
                height: 480,
            }),
        },
    )
    .await;
    let b = act(
        &browser,
        None,
        BrowserAction::CreateContext { viewport: None },
    )
    .await;
    assert_ne!(a.context_id, b.context_id);
    let nav = act(
        &browser,
        Some(&a),
        BrowserAction::Navigate {
            url: origin.clone(),
        },
    )
    .await;
    assert_eq!(nav.result["title"], "Agent fixture");
    act(
        &browser,
        Some(&b),
        BrowserAction::Navigate {
            url: origin.clone(),
        },
    )
    .await;
    let snapshot = act(&browser, Some(&a), BrowserAction::Snapshot).await;
    assert!(
        snapshot.result["ax"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["role"] == "button" && node["name"] == "Commit")
    );
    act(
        &browser,
        Some(&a),
        BrowserAction::Click {
            selector: "role=button[name=Commit]".into(),
        },
    )
    .await;
    act(
        &browser,
        Some(&a),
        BrowserAction::Type {
            selector: "#message".into(),
            text: "中文😀".into(),
            mode: Default::default(),
            delay_ms: 0,
            clear_first: true,
            submit: false,
        },
    )
    .await;
    act(
        &browser,
        Some(&a),
        BrowserAction::Select {
            selector: "role=combobox[name=Color]".into(),
            values: vec!["red".into()],
        },
    )
    .await;
    let values = act(&browser, Some(&a), evaluate_action("[document.body.dataset.clicked, document.querySelector('input').value, document.querySelector('select').value, innerWidth]")).await;
    assert_eq!(values.result["value"], json!(["yes", "中文😀", "red", 640]));

    act(
        &browser,
        Some(&a),
        BrowserAction::KeyDown {
            key: "Shift".into(),
        },
    )
    .await;
    let cancel = CancellationToken::new();
    let waiting = browser.execute(
        request(
            Some(&a),
            BrowserAction::Wait {
                selector: Some("#absent".into()),
                duration_ms: None,
            },
        ),
        cancel.clone(),
    );
    let (result, ()) = tokio::join!(waiting, async {
        time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    assert_eq!(result.unwrap_err().code, ToolErrorCode::Cancelled);
    browser.release_held_keys().await.unwrap();
    assert_eq!(
        act(
            &browser,
            Some(&a),
            evaluate_action("document.body.dataset.released")
        )
        .await
        .result["value"],
        "yes"
    );

    act(
        &browser,
        Some(&a),
        evaluate_action("document.cookie='agent=one; Path=/'; localStorage.setItem('key','value')"),
    )
    .await;
    assert_eq!(
        act(
            &browser,
            Some(&b),
            evaluate_action("[document.cookie, localStorage.getItem('key')]")
        )
        .await
        .result["value"],
        json!(["", null])
    );
    let exported = act(&browser, Some(&a), BrowserAction::ExportStorageState)
        .await
        .result;
    assert!(
        exported["cookies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cookie| cookie["name"] == "agent")
    );
    assert_eq!(
        exported["origins"],
        json!([{"origin": origin, "localStorage": [{"name": "key", "value": "value"}]}])
    );
    act(
        &browser,
        Some(&b),
        BrowserAction::ImportStorageState {
            storage_state: exported,
        },
    )
    .await;
    assert_eq!(
        act(
            &browser,
            Some(&b),
            evaluate_action("[document.cookie, localStorage.getItem('key')]")
        )
        .await
        .result["value"],
        json!(["agent=one", "value"])
    );

    let screenshot = act(
        &browser,
        Some(&a),
        BrowserAction::Screenshot { full_page: true },
    )
    .await;
    let [BrowserArtifact::Screenshot { data_base64 }] = screenshot.artifacts.as_slice() else {
        panic!("expected PNG artifact")
    };
    assert_eq!(
        &STANDARD.decode(data_base64).unwrap()[..8],
        b"\x89PNG\r\n\x1a\n"
    );
    let download = act(
        &browser,
        Some(&a),
        BrowserAction::Download {
            selector: "text=Download fixture".into(),
        },
    )
    .await;
    let [BrowserArtifact::Download { file_id, name }] = download.artifacts.as_slice() else {
        panic!("expected staged file")
    };
    assert_eq!(name, "fixture.txt");
    assert_eq!(
        tokio::fs::read(
            staging
                .path()
                .join(a.context_id.as_deref().unwrap())
                .join(file_id)
        )
        .await
        .unwrap(),
        b"fixture file"
    );
    let tab = act(&browser, Some(&a), BrowserAction::NewTab { viewport: None }).await;
    assert_ne!(tab.page_id, a.page_id);
    assert_eq!(tab.context_id, a.context_id);

    act(
        &browser,
        Some(&a),
        BrowserAction::Navigate {
            url: "about:blank".into(),
        },
    )
    .await;
    drop(browser);
    let restarted = fixture_browser(endpoint, staging.path(), origins.path()).await;
    assert_eq!(
        act(&restarted, Some(&a), BrowserAction::Snapshot)
            .await
            .result["url"],
        "about:blank"
    );
    let state = act(&restarted, Some(&a), BrowserAction::ExportStorageState)
        .await
        .result;
    assert_eq!(
        state["origins"],
        json!([{"origin": origin, "localStorage": [{"name": "key", "value": "value"}]}])
    );
    act(&restarted, Some(&a), BrowserAction::CloseContext).await;
    let expired = restarted
        .execute(
            request(Some(&a), BrowserAction::Snapshot),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(expired.code, ToolErrorCode::SessionExpired);
    assert_eq!(
        act(&restarted, Some(&b), BrowserAction::Snapshot)
            .await
            .result["title"],
        "Agent fixture"
    );

    let connection = restarted.connection.lock().await.as_ref().unwrap().clone();
    let _ = connection
        .call(None, "Browser.close", json!({}), &CancellationToken::new())
        .await;
    drop(child);
    fixture_server.abort();
}

struct TestProcess(Child);

impl Drop for TestProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn fixture_browser(endpoint: SocketAddrV4, staging: &Path, origins: &Path) -> CdpBrowser {
    let browser = CdpBrowser::new(CdpConfig {
        endpoint,
        chromium_uid: 0,
        download_dir: staging.to_path_buf(),
        origins_dir: origins.to_path_buf(),
    })
    .unwrap();
    // This fixture spawned the local Chromium itself. Linux listener ownership
    // is independently tested with proc socket-table fixtures.
    let connection = Connection::connect_checked(&browser.http, endpoint, || async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(SocketAddr::V4(endpoint).ip(), Ipv4Addr::LOCALHOST);
    browser
        .recover(&connection, &CancellationToken::new())
        .await
        .unwrap();
    *browser.connection.lock().await = Some(Arc::new(connection));
    browser
        .egress()
        .install(
            "fixture".into(),
            pplx_space_net_common::NetworkPolicy::deny_all(),
        )
        .await
        .unwrap();
    browser
}

async fn act(
    browser: &CdpBrowser,
    target: Option<&BrowserActionResponse>,
    action: BrowserAction,
) -> BrowserActionResponse {
    let kind = format!("{:?}", std::mem::discriminant(&action));
    time::timeout(
        Duration::from_secs(15),
        browser.execute(request(target, action), CancellationToken::new()),
    )
    .await
    .unwrap_or_else(|_| panic!("browser action timed out {kind}"))
    .unwrap_or_else(|error| panic!("browser action {kind}: {error:?}"))
}

fn request(target: Option<&BrowserActionResponse>, action: BrowserAction) -> BrowserActionRequest {
    BrowserActionRequest {
        action_id: Uuid::now_v7(),
        boot_id: Uuid::now_v7(),
        policy_version: "fixture".into(),
        context_id: target.and_then(|response| response.context_id.clone()),
        page_id: target.and_then(|response| response.page_id.clone()),
        timeout_ms: 15_000,
        action,
    }
}

fn evaluate_action(expression: &str) -> BrowserAction {
    BrowserAction::Evaluate {
        expression: expression.into(),
    }
}
