use std::sync::atomic::{AtomicUsize, Ordering};

use agent_sandbox_protocol::{
    BrowserAction,
    guest::{ActionReceipt, BrowserActionResponse, GUEST_TOKEN_HEADER},
};
use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::header,
};
use serde::de::DeserializeOwned;
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Default)]
struct Browser {
    calls: AtomicUsize,
    waiting: CancellationToken,
    cleaning: CancellationToken,
    allow_cleanup: CancellationToken,
}

#[async_trait]
impl BrowserBackend for Browser {
    async fn health(&self) -> Result<(), ToolError> {
        Ok(())
    }

    async fn execute(
        &self,
        request: BrowserActionRequest,
        cancel: CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if matches!(request.action, BrowserAction::Wait { .. }) {
            self.waiting.cancel();
            cancel.cancelled().await;
            return Err(crate::backend::error(
                ToolErrorCode::Cancelled,
                "cancelled test action",
            ));
        }
        Ok(BrowserActionResponse {
            context_id: None,
            page_id: None,
            result: json!({"fixture":true}),
            artifacts: vec![],
        })
    }

    async fn release_held_keys(&self) -> Result<(), ToolError> {
        self.cleaning.cancel();
        self.allow_cleanup.cancelled().await;
        Ok(())
    }
}

struct Fixture {
    _temp: TempDir,
    token: PathBuf,
    browser: Arc<Browser>,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let token = temp.path().join("guest.token");
        let browser = Arc::new(Browser::default());
        let app = router(
            browser.clone(),
            EgressProxy::new("").unwrap(),
            token.clone(),
            CancellationToken::new(),
            TaskTracker::new(),
        );
        Self {
            _temp: temp,
            token,
            browser,
            app,
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: impl serde::Serialize,
        authenticated: bool,
    ) -> Response {
        self.app
            .clone()
            .oneshot(request(method, path, body, authenticated))
            .await
            .unwrap()
    }

    async fn provision(&self) -> AuthState {
        self.write_token().await;
        decode(
            self.send("PUT", "/v1/policy", make_policy("test-policy"), true)
                .await,
        )
        .await
    }

    async fn write_token(&self) {
        tokio::fs::write(&self.token, format!("{TOKEN}\n"))
            .await
            .unwrap();
    }
}

fn request(method: &str, path: &str, body: impl serde::Serialize, authenticated: bool) -> Request {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if authenticated {
        request = request.header(GUEST_TOKEN_HEADER, TOKEN);
    }
    request
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

fn make_policy(version: &str) -> BrowserPolicy {
    BrowserPolicy {
        version: version.to_owned(),
        egress: json!({"default_action":"deny"}),
    }
}

fn make_action(state: &AuthState, action: BrowserAction) -> BrowserActionRequest {
    BrowserActionRequest {
        action_id: Uuid::now_v7(),
        boot_id: state.boot_id,
        policy_version: state
            .policy_version
            .clone()
            .unwrap_or_else(|| "test-policy".to_owned()),
        context_id: None,
        page_id: None,
        timeout_ms: 10_000,
        action,
    }
}

async fn decode<T: DeserializeOwned>(response: Response) -> T {
    serde_json::from_slice(
        &to_bytes(response.into_body(), BRIDGE_MAX_BYTES)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn readiness_requires_provisioned_auth_current_boot_and_current_policy() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.send("GET", "/healthz", (), false).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        fixture
            .send("GET", "/v1/auth/verify", (), false)
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture.write_token().await;
    assert_eq!(
        fixture
            .send("GET", "/v1/auth/verify", (), false)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let initial: AuthState = decode(fixture.send("GET", "/v1/auth/verify", (), true).await).await;
    assert!(initial.ok && initial.policy_version.is_none());
    let mut run = make_action(&initial, BrowserAction::Snapshot);
    let path = "/v1/browser/action";
    assert_eq!(
        fixture.send("POST", path, &run, true).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let ready = fixture.provision().await;
    assert_eq!(ready.boot_id, initial.boot_id);
    let conflicting = BrowserPolicy {
        version: "test-policy".to_owned(),
        egress: json!({"default_action":"allow"}),
    };
    assert_eq!(
        fixture
            .send("PUT", "/v1/policy", conflicting, true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    run.boot_id = Uuid::now_v7();
    assert_eq!(
        fixture.send("POST", path, &run, true).await.status(),
        StatusCode::CONFLICT
    );
    run.boot_id = ready.boot_id;
    let receipt: ActionReceipt = decode(fixture.send("POST", path, &run, true).await).await;
    assert!(matches!(receipt.outcome, ActionOutcome::Succeeded { .. }));
    let cached: ActionReceipt = decode(fixture.send("POST", path, &run, true).await).await;
    assert_eq!(cached.action_id, run.action_id);
    assert_eq!(fixture.browser.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_survives_disconnected_caller_and_acknowledges_only_after_cleanup() {
    let fixture = Fixture::new();
    let state = fixture.provision().await;
    let job = make_action(
        &state,
        BrowserAction::Wait {
            selector: None,
            duration_ms: Some(5000),
        },
    );
    let in_flight = tokio::spawn(fixture.app.clone().oneshot(request(
        "POST",
        "/v1/browser/action",
        &job,
        true,
    )));
    timeout(Duration::from_secs(2), fixture.browser.waiting.cancelled())
        .await
        .unwrap();
    in_flight.abort();
    assert!(in_flight.await.unwrap_err().is_cancelled());
    let path = format!("/v1/actions/{}:cancel", job.action_id);
    let confirmation = tokio::spawn(
        fixture
            .app
            .clone()
            .oneshot(request("POST", &path, (), true)),
    );
    timeout(Duration::from_secs(2), fixture.browser.cleaning.cancelled())
        .await
        .unwrap();
    assert!(!confirmation.is_finished());
    fixture.browser.allow_cleanup.cancel();
    let receipt: ActionReceipt = decode(confirmation.await.unwrap().unwrap()).await;
    assert_eq!(receipt.boot_id, state.boot_id);
    assert!(
        matches!(receipt.outcome, ActionOutcome::Failed {error} if error.code == ToolErrorCode::Cancelled)
    );

    let delayed = make_action(&state, BrowserAction::Snapshot);
    let path = format!("/v1/actions/{}:cancel", delayed.action_id);
    assert_eq!(
        fixture.send("POST", &path, (), true).await.status(),
        StatusCode::CONFLICT
    );
    let receipt: ActionReceipt = decode(
        fixture
            .send("POST", "/v1/browser/action", delayed, true)
            .await,
    )
    .await;
    assert!(
        matches!(receipt.outcome, ActionOutcome::Failed {error} if error.code == ToolErrorCode::Cancelled)
    );
    assert_eq!(fixture.browser.calls.load(Ordering::SeqCst), 1);
}
