use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

use pplx_space_spaced_guest_ui_model::{BrowserAction, BrowserActionRequest, ToolErrorCode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::browser::cdp::{CdpBrowser, CdpConfig, Connection};

use super::*;

use super::BrowserBackend;

fn browser() -> Arc<CdpBrowser> {
    Arc::new(
        CdpBrowser::new(CdpConfig {
            endpoint: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9222),
            chromium_uid: 1000,
            download_dir: std::env::temp_dir(),
            origins_dir: std::env::temp_dir(),
        })
        .unwrap(),
    )
}

#[tokio::test]
async fn browser_write_is_denied_until_policy_sync() {
    let browser = browser();
    let error = browser
        .execute(
            BrowserActionRequest {
                action_id: Uuid::now_v7(),
                boot_id: Uuid::now_v7(),
                policy_version: "local".into(),
                context_id: None,
                page_id: None,
                timeout_ms: 15_000,
                action: BrowserAction::CreateContext { viewport: None },
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::PolicyDenied);
}

#[tokio::test]
async fn default_context_starts_empty_and_invalidate_clears_cache() {
    let context = DefaultBrowserContext::new(browser());
    assert_eq!(context.current().await, None);
    context.invalidate().await;
    assert_eq!(context.current().await, None);
}

#[tokio::test]
#[ignore = "requires an isolated local Chromium process set in AGENT_TEST_CHROMIUM"]
async fn default_isolated_context_create_reuse_invalidate_and_recreate() {
    let chromium = ChromiumFixture::spawn().await;
    let context = DefaultBrowserContext::new(chromium.browser.clone());
    let cancel = CancellationToken::new();

    let first = context
        .ensure(&cancel)
        .await
        .expect("create default context");
    assert_eq!(context.current().await.as_deref(), Some(first.as_str()));

    let reused = context
        .ensure(&cancel)
        .await
        .expect("reuse default context");
    assert_eq!(reused, first);

    chromium
        .browser
        .execute(
            action(Some(&first), BrowserAction::CloseContext),
            cancel.clone(),
        )
        .await
        .expect("close default context");

    let expired = context.ensure(&cancel).await.unwrap_err();
    assert_eq!(expired.code, ToolErrorCode::SessionExpired);
    assert_eq!(context.current().await, None);

    let second = context
        .ensure(&cancel)
        .await
        .expect("recreate default context");
    assert_ne!(second, first);

    chromium.shutdown().await;
}

fn action(context_id: Option<&str>, action: BrowserAction) -> BrowserActionRequest {
    BrowserActionRequest {
        action_id: Uuid::now_v7(),
        boot_id: Uuid::now_v7(),
        policy_version: "local".into(),
        context_id: context_id.map(str::to_owned),
        page_id: None,
        timeout_ms: 15_000,
        action,
    }
}

struct ChromiumFixture {
    child: TestProcess,
    browser: Arc<CdpBrowser>,
    _profile: tempfile::TempDir,
    _staging: tempfile::TempDir,
    _origins: tempfile::TempDir,
}

impl ChromiumFixture {
    async fn spawn() -> Self {
        let binary = std::env::var_os("AGENT_TEST_CHROMIUM")
            .expect("set AGENT_TEST_CHROMIUM to the Chromium executable");
        let profile = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let origins = tempfile::tempdir().unwrap();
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
        let endpoint = wait_for_devtools(profile.path()).await;
        let browser = fixture_browser(endpoint, staging.path(), origins.path()).await;
        Self {
            child,
            browser: Arc::new(browser),
            _profile: profile,
            _staging: staging,
            _origins: origins,
        }
    }

    async fn shutdown(self) {
        if let Some(connection) = self.browser.connection.lock().await.as_ref().cloned() {
            let _ = connection
                .call(
                    None,
                    "Browser.close",
                    serde_json::json!({}),
                    &CancellationToken::new(),
                )
                .await;
        }
        drop(self.child);
    }
}

struct TestProcess(Child);

impl Drop for TestProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_for_devtools(profile: &Path) -> SocketAddrV4 {
    time::timeout(Duration::from_secs(15), async {
        let file = profile.join("DevToolsActivePort");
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
    .expect("Chromium published its temporary debugging port")
}

async fn fixture_browser(endpoint: SocketAddrV4, staging: &Path, origins: &Path) -> CdpBrowser {
    let browser = CdpBrowser::new(CdpConfig {
        endpoint,
        chromium_uid: 0,
        download_dir: staging.to_path_buf(),
        origins_dir: origins.to_path_buf(),
    })
    .unwrap();
    let connection = Connection::connect_checked(&browser.http, endpoint, || async { Ok(()) })
        .await
        .unwrap();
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
