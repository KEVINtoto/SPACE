use std::{io::Cursor, sync::Arc, time::Duration};

use agent_sandbox_protocol::{FrameToken, ToolErrorCode, WorkspaceTopology};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use super::fixture::{Fixture, ORIGIN, PAGE_ORIGIN};

const SESSION: &str = "desktop";
const PAGE_SERVER: &str = include_str!("page_server.py");

#[tokio::test]
#[ignore = "requires the phase 6 Docker image and NET_ADMIN"]
async fn native_port_sessions_drive_the_same_desktop_from_all_three_tools() {
    let fixture = Fixture::start(WorkspaceTopology::Unified, true).await;
    fixture.assert_http_auth().await;
    run_code_languages_and_start_pages(&fixture).await;
    code_deadline_and_mcp_cancellation(&fixture).await;

    let first = fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"navigate","url":format!("{PAGE_ORIGIN}/first")}),
        )
        .await;
    let context = first.result["context_id"].as_str().unwrap();
    let page = first.result["page_id"].as_str().unwrap();
    assert_eq!(
        first.result["data"]["title"],
        "SPACE desktop fixture /first"
    );
    let snapshot = fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"snapshot","context_id":context,"page_id":page}),
        )
        .await;
    assert!(
        snapshot.result["data"]
            .to_string()
            .contains("Desktop target")
    );

    let second = fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"new_tab","context_id":context}),
        )
        .await;
    let second_page = second.result["page_id"].as_str().unwrap();
    assert_ne!(page, second_page);
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"navigate","context_id":context,"page_id":second_page,
        "url":format!("{PAGE_ORIGIN}/second")}),
        )
        .await;

    // Selecting the first tab through CDP brings it to the X11 foreground.
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"snapshot","context_id":context,"page_id":page}),
        )
        .await;
    let observed = fixture
        .ok("run_computer", SESSION, json!({"action":"observe"}))
        .await;
    let baseline = frame_id(&observed.result);
    let (x, y) = locate_color(&fixture.artifact(&observed, 0).await, [22, 149, 211]);
    let (status, rejected) = fixture
        .call(
            "run_computer",
            SESSION,
            json!({"action":"click","x":x,"y":y}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(rejected.error.unwrap().code, ToolErrorCode::StaleFrame);
    let clicked = fixture.ok("run_computer", SESSION, json!({
        "action":"click","x":x,"y":y,"expected_frame_id":baseline,"capture":"before_and_after"
    })).await;
    let clicked_frame = frame_id(&clicked.result);
    assert_eq!(clicked_frame.boot_epoch, baseline.boot_epoch);
    assert!(clicked_frame.seq > baseline.seq);
    assert_eq!(clicked.result["settled"], true);
    assert_eq!(clicked.artifacts.len(), 2);
    assert_eq!(
        evaluate(
            &fixture,
            context,
            page,
            "document.querySelector('#count').textContent"
        )
        .await,
        "1"
    );
    assert_eq!(
        evaluate(
            &fixture,
            context,
            second_page,
            "document.querySelector('#count').textContent"
        )
        .await,
        "0"
    );

    // The small animation is away from the button, while a change to the
    // button itself must invalidate a baseline.
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"click","context_id":context,"page_id":page,"selector":"#target"}),
        )
        .await;
    let fence = fixture
        .ok("run_computer", SESSION, json!({"action":"observe"}))
        .await;
    evaluate(
        &fixture,
        context,
        page,
        "document.querySelector('#target').style.background = '#e32040'",
    )
    .await;
    let (status, changed) = fixture
        .call(
            "run_computer",
            SESSION,
            json!({
                "action":"click","x":x,"y":y,"expected_frame_id":frame_id(&fence.result)
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(changed.error.unwrap().details["reason"], "target_changed");
    assert_eq!(
        evaluate(
            &fixture,
            context,
            page,
            "document.querySelector('#count').textContent"
        )
        .await,
        "2"
    );

    browser_waits_for_unobstructed_target(&fixture, context, page).await;
    clipboard_and_keyframes(&fixture, context, page).await;
    browser_artifacts_isolation_and_recovery(&fixture, context, page).await;
    check_guest_boundary(&fixture).await;
    fixture.shutdown().await;
}

async fn browser_waits_for_unobstructed_target(fixture: &Fixture, context: &str, page: &str) {
    let covering = evaluate(
        fixture,
        context,
        page,
        r#"(() => {
            const target = document.querySelector('#target');
            const rect = target.getBoundingClientRect();
            const overlay = document.createElement('div');
            overlay.id = 'test-overlay';
            Object.assign(overlay.style, { position: 'fixed', inset: '0', zIndex: '10' });
            document.body.append(overlay);
            return document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2).id;
        })()"#,
    )
    .await;
    assert_eq!(covering, "test-overlay");
    let (_, blocked) = fixture.call("run_browser", SESSION, json!({
        "action":"click","context_id":context,"page_id":page,"selector":"#target","timeout_ms":750
    })).await;
    assert_eq!(blocked.error.unwrap().code, ToolErrorCode::Timeout);
    assert_eq!(
        evaluate(
            fixture,
            context,
            page,
            "document.querySelector('#count').textContent"
        )
        .await,
        "2"
    );
    evaluate(
        fixture,
        context,
        page,
        "document.querySelector('#test-overlay').remove()",
    )
    .await;
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"click","context_id":context,"page_id":page,"selector":"#target"}),
        )
        .await;
    assert_eq!(
        evaluate(
            fixture,
            context,
            page,
            "document.querySelector('#count').textContent"
        )
        .await,
        "3"
    );
}

async fn run_code_languages_and_start_pages(fixture: &Fixture) {
    let started = fixture.ok("run_code", SESSION, json!({
        "language":"shell",
        "code":"set -eu\nprintf ready > durable.txt\nnohup python3 -u page_server.py </dev/null > page-server.log 2>&1 &\nfor i in $(seq 1 80); do if curl -fsS --max-time 1 http://127.0.0.1:18999/ >/dev/null 2>&1; then break; fi; sleep .05; done\ncurl -fsS --max-time 1 http://127.0.0.1:18999/ >/dev/null\nprintf 'ready %s %s %s' \"$(ulimit -u)\" \"$(ulimit -v)\" \"$(cat /proc/self/oom_score_adj)\"",
        "files":[{"path":"page_server.py","data_base64":STANDARD.encode(PAGE_SERVER)}],
        "collect_artifacts":["durable.txt"]
    })).await;
    assert_eq!(started.result["stdout"], "ready 256 8388608 500");
    assert_eq!(started.result["output_complete"], true);
    assert_eq!(fixture.artifact(&started, 0).await.as_ref(), b"ready");
    for (language, code) in [
        ("python", "print(open('durable.txt').read(), end='')"),
        (
            "node",
            "process.stdout.write(require('fs').readFileSync('durable.txt'))",
        ),
    ] {
        let result = fixture
            .ok(
                "run_code",
                SESSION,
                json!({"language":language,"code":code}),
            )
            .await;
        assert_eq!(result.sandbox_id, started.sandbox_id);
        assert_eq!(result.result["stdout"], "ready");
        assert_eq!(result.result["output_complete"], true);
    }
}

async fn code_deadline_and_mcp_cancellation(fixture: &Fixture) {
    let (status, result) = fixture
        .call(
            "run_code",
            SESSION,
            json!({
                "language":"shell","code":"trap '' TERM; while :; do :; done","timeout_ms":700
            }),
        )
        .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(result.error.unwrap().code, ToolErrorCode::Timeout);

    let session = fixture.mcp_session().await;
    let input = json!({
        "session_id":SESSION,"call_id":"desktop-mcp-cancel","language":"shell",
        "code":"touch code-running; exec sleep 30"
    });
    let running = fixture.rpc_response(
        Some(&session),
        ORIGIN,
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_code","arguments":input}
        }),
    );
    let verify =
        async {
            timeout(Duration::from_secs(12), async {
                loop {
                    let check = fixture.ok("run_code", SESSION, json!({
                    "language":"shell","code":"if test -e code-running; then printf yes; fi"
                })).await;
                    if check.result["stdout"] == "yes" {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                let response = fixture.rpc_response(Some(&session), ORIGIN, json!({
                "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}
            })).await;
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                loop {
                    let receipt: Value = fixture
                        .tool_request("run_code", SESSION, input.clone())
                        .send()
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    if receipt["error"]["code"] == "CANCELLED" {
                        break;
                    }
                    assert_eq!(receipt["error"]["code"], "IN_FLIGHT", "{receipt}");
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("MCP did not cancel the running guest process");
        };
    tokio::pin!(running, verify);
    tokio::select! {
        _ = &mut verify => (),
        response = &mut running => {
            assert!(response.status().is_success());
            verify.await;
            drop(response);
        }
    }
}

async fn clipboard_and_keyframes(fixture: &Fixture, context: &str, page: &str) {
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"click","context_id":context,"page_id":page,"selector":"#text"}),
        )
        .await;
    assert_eq!(
        evaluate(
            fixture,
            context,
            page,
            r#"(() => {
                window.fixtureClipboardEvents = [];
                document.addEventListener('keydown', event => fixtureClipboardEvents.push([event.key, event.ctrlKey]));
                document.addEventListener('paste', event => fixtureClipboardEvents.push(event.clipboardData.getData('text/plain')));
                return [document.activeElement.id, document.hasFocus()];
            })()"#,
        )
        .await,
        json!(["text", true])
    );
    fixture.ok("run_computer", SESSION, json!({
        "action":"clipboard_write","frame_fence":"none","capture":"none","text":"original clipboard"
    })).await;
    fixture.ok("run_computer", SESSION, json!({
        "action":"type","frame_fence":"none","capture":"none","text":"SPACE 雪 🙂","restore_clipboard":true
    })).await;
    assert_eq!(
        evaluate(
            fixture,
            context,
            page,
            r#"new Promise(resolve => {
                const input = document.querySelector('#text');
                const result = () => resolve([input.value, fixtureClipboardEvents]);
                if (input.value) result();
                else {
                    input.addEventListener('input', result, {once:true});
                    setTimeout(result, 1200);
                }
            })"#
        )
        .await,
        json!([
            "SPACE 雪 🙂",
            [["Control", true], ["v", true], "SPACE 雪 🙂"]
        ])
    );
    let read = json!({"action":"clipboard_read","capture":"none","call_id":"desktop-clipboard"});
    let clipboard = fixture.ok("run_computer", SESSION, read.clone()).await;
    assert_eq!(clipboard.result["clipboard"], "original clipboard");
    let replay = fixture.ok("run_computer", SESSION, read).await;
    assert!(replay.redacted_on_replay);
    assert!(replay.result["clipboard"].is_null());
    desktop_shortcut(fixture, "Mod+a").await;
    desktop_shortcut(fixture, "Ctrl+c").await;
    let copied = fixture
        .ok(
            "run_computer",
            SESSION,
            json!({"action":"clipboard_read","capture":"none"}),
        )
        .await;
    assert_eq!(copied.result["clipboard"], "SPACE 雪 🙂");
    evaluate(
        fixture,
        context,
        page,
        "document.querySelector('#text').value = ''",
    )
    .await;
    desktop_shortcut(fixture, "Ctrl+v").await;
    assert_eq!(
        evaluate(
            fixture,
            context,
            page,
            "document.querySelector('#text').value"
        )
        .await,
        "SPACE 雪 🙂"
    );

    let observed = fixture
        .ok("run_computer", SESSION, json!({"action":"observe"}))
        .await;
    let (x, y) = locate_color(&fixture.artifact(&observed, 0).await, [159, 45, 203]);
    let drag = fixture.ok("run_computer", SESSION, json!({
        "action":"drag","from":{"x":x-60,"y":y},"to":{"x":x+60,"y":y},
        "expected_frame_id":frame_id(&observed.result),"capture":"keyframes","max_frames":5,"interval_ms":100
    })).await;
    assert!(
        drag.artifacts.len() >= 3,
        "drag did not include an intermediate frame"
    );
    assert!(drag.artifacts.len() <= 5);
    let mut green_pixels = Vec::new();
    for index in 0..drag.artifacts.len() {
        let (_, _, pixels) = decode_rgb(&fixture.artifact(&drag, index).await);
        green_pixels.push(
            pixels
                .as_chunks::<3>()
                .0
                .iter()
                .filter(|pixel| **pixel == [42, 241, 131])
                .count(),
        );
    }
    let final_pixels = *green_pixels.last().unwrap();
    assert_eq!(green_pixels[0], 0);
    assert!(
        green_pixels[1..]
            .iter()
            .any(|&count| 0 < count && count < final_pixels)
    );
}

async fn browser_artifacts_isolation_and_recovery(fixture: &Fixture, context: &str, page: &str) {
    let screenshot = fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"screenshot","context_id":context,"page_id":page}),
        )
        .await;
    assert!(
        fixture
            .artifact(&screenshot, 0)
            .await
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    let download = fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"download","context_id":context,"page_id":page,"selector":"#download"}),
        )
        .await;
    assert_eq!(
        fixture.artifact(&download, 0).await.as_ref(),
        b"space desktop fixture download\n"
    );

    evaluate(
        fixture,
        context,
        page,
        "document.cookie = 'fixture=first; Path=/'",
    )
    .await;
    let second = fixture
        .ok("run_browser", SESSION, json!({"action":"create_context"}))
        .await;
    let other = second.result["context_id"].as_str().unwrap();
    let other_page = second.result["page_id"].as_str().unwrap();
    fixture.ok("run_browser", SESSION, json!({"action":"navigate","context_id":other,"page_id":other_page,"url":format!("{PAGE_ORIGIN}/separate")})).await;
    assert_eq!(
        evaluate(fixture, other, other_page, "document.cookie").await,
        ""
    );
    assert_eq!(
        evaluate(fixture, context, page, "document.cookie").await,
        "fixture=first"
    );

    check_browser_controls_without_cdp(fixture, other, other_page).await;

    for (action, expected) in [("suspend", "suspended"), ("wake", "active")] {
        let state: Value = fixture
            .post(&format!(
                "/v1/workspaces/{}:{action}",
                screenshot.workspace_id
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state["state"], expected);
    }
    fixture.desktops[0].restart("browserd").await;
    assert_eq!(
        evaluate(fixture, context, page, "document.cookie").await,
        "fixture=first"
    );

    let observed = fixture
        .ok("run_computer", SESSION, json!({"action":"observe"}))
        .await;
    for _ in 0..16 {
        fixture
            .ok("run_computer", SESSION, json!({"action":"observe"}))
            .await;
    }
    let (status, stale) = fixture
        .call(
            "run_computer",
            SESSION,
            json!({
                "action":"click","x":12,"y":12,"expected_frame_id":frame_id(&observed.result)
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale.error.unwrap().details["reason"], "frame_evicted");
    let observed = fixture
        .ok("run_computer", SESSION, json!({"action":"observe"}))
        .await;
    fixture.desktops[0].restart("computerd").await;
    let (status, stale) = fixture
        .call(
            "run_computer",
            SESSION,
            json!({
                "action":"click","x":12,"y":12,"expected_frame_id":frame_id(&observed.result)
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        stale.error.unwrap().details["reason"],
        "generation_mismatch"
    );

    fixture.desktops[0].restart("browser").await;
    let (status, expired) = fixture
        .call(
            "run_browser",
            SESSION,
            json!({
                "action":"snapshot","context_id":context,"page_id":page
            }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(expired.error.unwrap().code, ToolErrorCode::SessionExpired);
}

async fn check_browser_controls_without_cdp(fixture: &Fixture, context: &str, page: &str) {
    fixture
        .ok(
            "run_code",
            SESSION,
            json!({"language":"shell","code":"printf '<title>Local file fixture</title>Private fixture text' > /tmp/space-agent-fixture.html; chmod 0644 /tmp/space-agent-fixture.html"}),
        )
        .await;
    let readable = fixture.desktops[0]
        .exec(
            "agentbrowser",
            &["test", "-r", "/tmp/space-agent-fixture.html"],
        )
        .await;
    assert!(readable.status.success());
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"snapshot","context_id":context,"page_id":page}),
        )
        .await;

    // Restarting browserd disconnects CDP while leaving the Chromium tab alive.
    // The computer tool can restore the proxy policy without attaching to the tab.
    fixture.desktops[0].restart("browserd").await;
    navigate_from_desktop(fixture, &format!("{PAGE_ORIGIN}/desktop-proxy")).await;
    fixture
        .ok(
            "run_code",
            SESSION,
            json!({"language":"shell","code":"for i in $(seq 1 60); do test ! -e cors-denied || exit 0; sleep .05; done; exit 1"}),
        )
        .await;
    navigate_from_desktop(fixture, &format!("{PAGE_ORIGIN}/redirect-to-canary")).await;
    navigate_from_desktop(fixture, "http://127.0.0.1:18998/").await;
    navigate_from_desktop(fixture, "file:///tmp/space-agent-fixture.html").await;
    fixture
        .ok(
            "run_code",
            SESSION,
            json!({"language":"shell","code":"set -eu; test -e desktop-proxy-requested; test -e redirect-requested; test ! -e cors-allowed; test ! -e canary-contacted"}),
        )
        .await;

    let body = evaluate(fixture, context, page, "document.body.innerText").await;
    let body = body.as_str().unwrap();
    assert!(
        body.starts_with("This page is blocked") && body.contains("Your organization"),
        "Chromium did not display its managed-policy error: {body}"
    );
    check_proxy_revokes_tunnel(fixture).await;
}

async fn check_proxy_revokes_tunnel(fixture: &Fixture) {
    let desktop = &fixture.desktops[0];
    let client = desktop.exec("agentbrowser", &["python3", "-c", r#"
from pathlib import Path
from socket import create_connection

with create_connection(('127.0.0.1', 893), timeout=8) as channel, channel.makefile('rb') as response:
    channel.sendall(b'CONNECT 127.0.0.1:18997 HTTP/1.1\r\nHost: 127.0.0.1:18997\r\n\r\n')
    status = response.readline()
    assert status.startswith(b'HTTP/1.1 200 '), status
    for line in response:
        if line == b'\r\n':
            break
    Path('/tmp/agent-test-tunnel-open').touch()
    try:
        assert response.read(1) == b''
    except ConnectionResetError:
        pass
"#]);
    let update = async {
        let result = desktop
            .exec(
                "agentui",
                &[
                    "python3",
                    "-c",
                    r#"
import http.client
import json
import time
from pathlib import Path

deadline = time.monotonic() + 5
while not Path('/tmp/agent-test-tunnel-open').exists():
    if time.monotonic() > deadline:
        raise TimeoutError('proxy did not open the fixture tunnel')
    time.sleep(0.05)

connection = http.client.HTTPConnection('127.0.0.1', 891, timeout=3)
connection.request('PUT', '/v1/policy', json.dumps({
    'version': 'e2e-deny-tunnel', 'egress': {'default_action': 'deny'},
}), {
    'Content-Type': 'application/json',
    'x-agent-guest-token': Path('/run/agentui/guest.token').read_text().strip(),
})
response = connection.getresponse()
assert response.status == 200, response.status
assert json.load(response)['policy_version'] == 'e2e-deny-tunnel'
connection.close()
"#,
                ],
            )
            .await;
        assert!(
            result.status.success(),
            "proxy policy update failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let (result, ()) = tokio::join!(client, update);
    assert!(
        result.status.success(),
        "proxy did not close the live tunnel: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

async fn navigate_from_desktop(fixture: &Fixture, url: &str) {
    desktop_shortcut(fixture, "Ctrl+l").await;
    for action in [
        json!({"action":"type","text":url,"mode":"paste","frame_fence":"none","capture":"none"}),
        json!({"action":"key","key":"Enter","frame_fence":"none"}),
    ] {
        fixture.ok("run_computer", SESSION, action).await;
    }
}

async fn desktop_shortcut(fixture: &Fixture, key: &str) {
    fixture
        .ok(
            "run_computer",
            SESSION,
            json!({"action":"key_combo","key":key,"frame_fence":"none","capture":"none"}),
        )
        .await;
}

async fn check_guest_boundary(fixture: &Fixture) {
    fixture.ok("run_computer", SESSION, json!({
        "action":"clipboard_write","text":"Xauthority probe","frame_fence":"none","capture":"none"
    })).await;
    let authorized = fixture.desktops[0]
        .exec(
            "agentui",
            &[
                "env",
                "XAUTHORITY=/run/agentbrowser/Xauthority",
                "xclip",
                "-selection",
                "clipboard",
                "-o",
                "-display",
                ":99",
            ],
        )
        .await;
    assert!(authorized.status.success(), "authorized X11 probe failed");
    assert_eq!(authorized.stdout, b"Xauthority probe");
    fixture
        .ok(
            "run_code",
            SESSION,
            json!({"language":"shell","code":r#"
        set -eu
        test ! -w /opt/space-chromium
        test ! -r /run/agentbrowser/Xauthority
        test ! -r /run/agentui/guest.token
        test "$(cat /proc/sys/net/ipv4/ip_unprivileged_port_start)" -eq 1024
        test "$(id -un)" = user
        if command -v sudo >/dev/null && sudo -n true 2>/dev/null; then exit 1; fi
        if xclip -selection clipboard -o -display :99 >/dev/null 2>&1; then exit 1; fi
        for port in 891 892 893 9222; do
          if curl --noproxy '*' -sS --max-time 1 "http://127.0.0.1:$port/healthz" >/dev/null 2>&1; then
            exit 1
          fi
        done
    "#}),
        )
        .await;
    let browser = fixture.desktops[0]
        .exec(
            "agentbrowser",
            &[
                "/bin/sh",
                "-ec",
                "test ! -r /run/agentui/guest.token; test ! -w /opt/space-chromium; for port in 891 892; do if curl --noproxy '*' -sS --max-time 1 http://127.0.0.1:$port/healthz >/dev/null 2>&1; then exit 1; fi; done",
            ],
        )
        .await;
    assert!(
        browser.status.success(),
        "browser account could access a protected file or listener"
    );
    check_privileged_ports_during_restart(fixture).await;
}

async fn check_privileged_ports_during_restart(fixture: &Fixture) {
    let desktop = &fixture.desktops[0];
    let probe = desktop.exec(
        "user",
        &[
            "python3",
            "-c",
            r#"
import socket
import time
from pathlib import Path

pending = {891, 892, 893}
Path('/tmp/agent-test-watching-listeners').touch()
deadline = time.monotonic() + 6
while pending and time.monotonic() < deadline:
    listening = set()
    for line in Path('/proc/net/tcp').read_text().splitlines()[1:]:
        _, local, _, state, *_ = line.split()
        if state == '0A':
            listening.add(int(local.rsplit(':', 1)[1], 16))
    for port in pending - listening:
        with socket.socket() as server:
            try:
                server.bind(('127.0.0.1', port))
            except PermissionError:
                pending.remove(port)
            else:
                raise AssertionError(f'user was allowed to bind port {port}')
    if pending:
        time.sleep(0.01)
assert not pending, f'did not observe listeners close during restart: {sorted(pending)}'
"#,
        ],
    );
    let restart = async {
        let ready = desktop.exec("root", &["/bin/sh", "-ec", "for i in $(seq 1 100); do test ! -e /tmp/agent-test-watching-listeners || exit 0; sleep .05; done; exit 1"]).await;
        assert!(ready.status.success(), "listener probe did not start");
        tokio::join!(desktop.restart("browserd"), desktop.restart("computerd"));
    };
    let (result, ()) = tokio::join!(probe, restart);
    assert!(
        result.status.success(),
        "listener ownership probe failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[tokio::test]
#[ignore = "requires the phase 6 Docker image and NET_ADMIN"]
async fn command_bridge_spills_screenshots_and_transfers_artifacts_between_guests() {
    let fixture = Arc::new(Fixture::start(WorkspaceTopology::IsolatedByTool, false).await);
    let browser = fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"navigate","url":"about:blank"}),
        )
        .await;
    let context = browser.result["context_id"].as_str().unwrap();
    let page = browser.result["page_id"].as_str().unwrap();
    evaluate(
        &fixture,
        context,
        page,
        r#"(() => {
      const canvas = document.createElement('canvas');
      canvas.width = 480; canvas.height = 320;
      const context = canvas.getContext('2d');
      const data = context.createImageData(480, 320);
      let seed = 13;
      for (let i = 0; i < data.data.length; ++i) {
        seed ^= seed << 13; seed ^= seed >>> 17; seed ^= seed << 5;
        data.data[i] = i % 4 === 3 ? 255 : seed & 255;
      }
      context.putImageData(data, 0, 0);
      document.body.append(canvas);
      return canvas.width;
    })()"#,
    )
    .await;
    let observed = fixture
        .ok("run_computer", SESSION, json!({"action":"observe"}))
        .await;
    let png = fixture.artifact(&observed, 0).await;
    assert!(
        png.len() > 64 * 1024,
        "screenshot was too small for the bridge spill path"
    );
    let code = fixture.ok("run_code", SESSION, json!({
        "language":"python","code":"import pathlib; print(pathlib.Path('artifacts/desktop.png').read_bytes()[:8].hex())",
        "import_artifacts":[{"artifact_id":observed.artifacts[0].artifact_id,"path":"desktop.png"}]
    })).await;
    assert_ne!(observed.sandbox_id, code.sandbox_id);
    assert_eq!(code.result["stdout"], "89504e470d0a1a0a\n");

    evaluate(
        &fixture,
        context,
        page,
        "document.body.append(document.createElement('input')); document.querySelector('input').focus()",
    )
    .await;
    fixture
        .ok(
            "run_computer",
            SESSION,
            json!({"action":"key_down","key":"Control_L","frame_fence":"none","capture":"none"}),
        )
        .await;
    let runner = fixture.clone();
    let pending = tokio::spawn(async move {
        runner
            .call(
                "run_computer",
                SESSION,
                json!({"action":"wait","duration_ms":20000,
            "capture":"none","call_id":"bridge-ui-cancel"}),
            )
            .await
    });
    // Observe a running bridge command before sending cancel, so the test
    // exercises the guest receipt rather than a pre-dispatch cancellation.
    timeout(Duration::from_secs(15), async {
        loop {
            let process = fixture.desktops[1]
                .exec(
                    "root",
                    &[
                        "/bin/sh",
                        "-c",
                        r#"
for cmdline in /proc/[0-9]*/cmdline; do
  case "$(tr '\000' ' ' < "$cmdline" 2>/dev/null)" in
    '/usr/local/bin/agent-guest-ctl --service computer --op action '*) exit 0 ;;
  esac
done
exit 1
"#,
                    ],
                )
                .await;
            if process.status.success() {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("could not observe the live command bridge");
    let viewer = fixture.clone();
    let snapshot = json!({"action":"snapshot","context_id":context,"page_id":page});
    let mut waiting_browser =
        tokio::spawn(async move { viewer.ok("run_browser", SESSION, snapshot).await });
    assert!(
        timeout(Duration::from_millis(500), &mut waiting_browser)
            .await
            .is_err(),
        "the browser action ran while the computer action held the desktop"
    );
    let cancel = fixture
        .post("/v1/tools/calls/bridge-ui-cancel:cancel")
        .send()
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::ACCEPTED);
    let (status, result) = pending.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{result:?}");
    assert_eq!(result.error.unwrap().code, ToolErrorCode::Cancelled);
    waiting_browser.await.unwrap();
    fixture
        .ok(
            "run_computer",
            SESSION,
            json!({"action":"key","key":"a","frame_fence":"none","capture":"none"}),
        )
        .await;
    assert_eq!(
        evaluate(
            &fixture,
            context,
            page,
            "document.querySelector('input').value"
        )
        .await,
        "a",
        "cancellation left Control held in X11"
    );
    let spool = fixture.desktops[1]
        .exec(
            "agentui",
            &[
                "/bin/sh",
                "-ec",
                "test -z \"$(find /run/agentui/req /run/agentui/resp -mindepth 1 -print -quit)\"",
            ],
        )
        .await;
    assert!(spool.status.success(), "bridge spool was not cleaned");
    fixture.shutdown().await;
}

async fn evaluate(fixture: &Fixture, context: &str, page: &str, expression: &str) -> Value {
    fixture
        .ok(
            "run_browser",
            SESSION,
            json!({"action":"evaluate","context_id":context,
        "page_id":page,"expression":expression}),
        )
        .await
        .result["data"]["value"]
        .clone()
}

fn frame_id(result: &Value) -> FrameToken {
    serde_json::from_value(result["frame_id"].clone()).unwrap()
}

fn locate_color(png: &[u8], color: [u8; 3]) -> (u32, u32) {
    let (width, height, pixels) = decode_rgb(png);
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (width, 0, height, 0);
    let mut matches = 0;
    for (i, pixel) in pixels.as_chunks::<3>().0.iter().enumerate() {
        if *pixel == color {
            matches += 1;
            let x = i as u32 % width;
            let y = i as u32 / width;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    assert!(
        matches > 1000,
        "fixture target color {color:?} is not on screen"
    );
    ((min_x + max_x) / 2, (min_y + max_y) / 2)
}

fn decode_rgb(png: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgb);
    pixels.truncate(info.buffer_size());
    (info.width, info.height, pixels)
}
