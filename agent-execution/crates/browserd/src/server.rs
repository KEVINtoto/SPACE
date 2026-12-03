mod actions;

use std::{
    panic::AssertUnwindSafe,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use agent_sandbox_protocol::{
    ToolError, ToolErrorCode,
    guest::{
        ActionOutcome, AuthState, BRIDGE_MAX_BYTES, BrowserActionRequest, BrowserPolicy,
        GUEST_TOKEN_HEADER,
    },
    policy::MAX_TIMEOUT_MS,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use futures_util::FutureExt;
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::{
    fs::File,
    io::AsyncReadExt,
    time::{sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use self::actions::{
    Actions, Admission, Cancellation, CompletionRx, RegistryError, StoredReceipt, failed,
};
use crate::{
    backend::BrowserBackend,
    egress_proxy::{EgressProxy, PolicyInstallError},
};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

struct Server {
    backend: Arc<dyn BrowserBackend>,
    egress: EgressProxy,
    token_file: PathBuf,
    boot_id: Uuid,
    actions: Mutex<Actions>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
}

pub fn router(
    backend: Arc<dyn BrowserBackend>,
    egress: EgressProxy,
    token_file: PathBuf,
    shutdown: CancellationToken,
    tasks: TaskTracker,
) -> Router {
    let boot_id = Uuid::now_v7();
    let server = Arc::new(Server {
        backend,
        egress,
        token_file,
        boot_id,
        actions: Mutex::new(Actions::new(boot_id)),
        shutdown,
        tasks,
    });
    let protected = Router::new()
        .route("/auth/verify", get(verify))
        .route("/policy", put(set_policy))
        .route("/browser/action", post(action))
        .route("/actions/{id_and_operation}", post(cancel))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::from_fn_with_state(server.clone(), authenticate));
    Router::new()
        .route("/healthz", get(health))
        .nest("/v1", protected)
        .layer(DefaultBodyLimit::max(BRIDGE_MAX_BYTES))
        .with_state(server)
}

async fn authenticate(State(server): State<Arc<Server>>, request: Request, next: Next) -> Response {
    let Some(expected) = read_token(&server.token_file).await else {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "TOKEN_NOT_PROVISIONED");
    };
    if !authorized(request.headers(), &expected) {
        return fault(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    }
    next.run(request).await
}

async fn read_token(file: &FsPath) -> Option<[u8; 64]> {
    let mut bytes = Vec::with_capacity(66);
    File::open(file)
        .await
        .ok()?
        .take(66)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    let value = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    if value
        .iter()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        value.try_into().ok()
    } else {
        None
    }
}

fn authorized(headers: &HeaderMap, expected: &[u8; 64]) -> bool {
    let all = headers.get_all(GUEST_TOKEN_HEADER);
    let mut supplied = all.iter();
    let Some(value) = supplied.next() else {
        return false;
    };
    supplied.next().is_none() && bool::from(expected.as_slice().ct_eq(value.as_bytes()))
}

async fn health(State(server): State<Arc<Server>>) -> Response {
    if server.shutdown.is_cancelled()
        || !matches!(
            timeout(HEALTH_TIMEOUT, server.backend.health()).await,
            Ok(Ok(()))
        )
    {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "BROWSER_NOT_READY");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

async fn verify(State(server): State<Arc<Server>>) -> Response {
    json_response(
        StatusCode::OK,
        server.auth_state(server.egress.policy_version()),
    )
}

async fn set_policy(
    State(server): State<Arc<Server>>,
    body: Result<Json<BrowserPolicy>, JsonRejection>,
) -> Response {
    let Ok(Json(policy)) = body else {
        return fault(StatusCode::BAD_REQUEST, "INVALID_POLICY");
    };
    match server.egress.install(policy).await {
        Ok(version) => json_response(StatusCode::OK, server.auth_state(Some(version))),
        Err(PolicyInstallError::Invalid) => fault(StatusCode::BAD_REQUEST, "INVALID_POLICY"),
        Err(PolicyInstallError::VersionConflict) => {
            fault(StatusCode::CONFLICT, "POLICY_VERSION_CONFLICT")
        }
    }
}

async fn action(
    State(server): State<Arc<Server>>,
    body: Result<Json<BrowserActionRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(request) => request,
        Err(rejection) => return fault(rejection.status(), "INVALID_ACTION"),
    };
    if !(1..=MAX_TIMEOUT_MS).contains(&request.timeout_ms) {
        return fault(StatusCode::BAD_REQUEST, "INVALID_ACTION_TIMEOUT");
    }
    if server.boot_id != request.boot_id {
        return fault(StatusCode::CONFLICT, "BOOT_CHANGED");
    }
    if server.egress.policy_version().as_deref() != Some(&request.policy_version) {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "POLICY_NOT_PROVISIONED");
    }
    if server.shutdown.is_cancelled() {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "BROWSER_NOT_READY");
    }
    let admission = server
        .actions
        .lock()
        .expect("action registry lock poisoned")
        .start(request.action_id, &server.shutdown);
    match admission {
        Ok(Admission::Finished(result)) => result.response(),
        Ok(Admission::Started(cancel, result)) => {
            let worker = server.clone();
            server
                .tasks
                .spawn(async move { worker.execute(request, cancel).await });
            wait_result(result).await
        }
        Err(error) => registry_fault(error),
    }
}

async fn cancel(State(server): State<Arc<Server>>, Path(path): Path<String>) -> Response {
    let Some(id) = path
        .strip_suffix(":cancel")
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return fault(StatusCode::BAD_REQUEST, "INVALID_ACTION_ID");
    };
    let result = server
        .actions
        .lock()
        .expect("action registry lock poisoned")
        .cancel(id);
    match result {
        Ok(Cancellation::Wait(result)) => wait_result(result).await,
        Ok(Cancellation::Finished(result)) => result.response(),
        Err(error) => registry_fault(error),
    }
}

impl Server {
    fn auth_state(&self, policy_version: Option<String>) -> AuthState {
        AuthState {
            ok: true,
            policy_version,
            boot_id: self.boot_id,
        }
    }

    async fn execute(&self, request: BrowserActionRequest, cancel: CancellationToken) {
        let id = request.action_id;
        let outcome = AssertUnwindSafe(self.run_action(request, cancel))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                failed(
                    ToolErrorCode::OutcomeUnknown,
                    "browser action supervisor failed",
                )
            });
        let receipt = StoredReceipt::new(self.boot_id, id, outcome);
        self.actions
            .lock()
            .expect("action registry lock poisoned")
            .finish(id, receipt);
    }

    async fn run_action(
        &self,
        request: BrowserActionRequest,
        cancel: CancellationToken,
    ) -> ActionOutcome {
        if self.egress.policy_version().as_deref() != Some(&request.policy_version) {
            return failed(
                ToolErrorCode::PolicyDenied,
                "browser egress policy changed before the action",
            );
        }
        if cancel.is_cancelled() {
            return if self.cleanup_input().await {
                failed(
                    ToolErrorCode::Cancelled,
                    "browser action cancelled before execution",
                )
            } else {
                failed(
                    ToolErrorCode::OutcomeUnknown,
                    "browser input cleanup could not be confirmed",
                )
            };
        }
        let deadline = sleep(Duration::from_millis(request.timeout_ms));
        let (operation, timed_out) = {
            let operation = self.backend.execute(request, cancel.clone());
            tokio::pin!(operation);
            tokio::select! {
                biased;
                result = &mut operation => (Some(result), false),
                _ = cancel.cancelled() => (timeout(CLEANUP_TIMEOUT, &mut operation).await.ok(), false),
                _ = deadline => {
                    cancel.cancel();
                    (timeout(CLEANUP_TIMEOUT, &mut operation).await.ok(), true)
                },
            }
        };
        if (cancel.is_cancelled() || !matches!(operation, Some(Ok(_))))
            && !self.cleanup_input().await
        {
            return failed(
                ToolErrorCode::OutcomeUnknown,
                "browser input cleanup could not be confirmed",
            );
        }
        match operation {
            None => failed(
                ToolErrorCode::OutcomeUnknown,
                "browser action did not confirm that it stopped",
            ),
            Some(Ok(response)) => ActionOutcome::Succeeded { response },
            Some(Err(ToolError {
                code: ToolErrorCode::Cancelled,
                ..
            })) if timed_out => failed(
                ToolErrorCode::Timeout,
                "browser action exceeded its deadline",
            ),
            Some(Err(error)) => ActionOutcome::Failed { error },
        }
    }

    async fn cleanup_input(&self) -> bool {
        matches!(
            timeout(CLEANUP_TIMEOUT, self.backend.release_held_keys()).await,
            Ok(Ok(()))
        )
    }
}

async fn wait_result(mut result: CompletionRx) -> Response {
    if result.wait_for(Option::is_some).await.is_err() {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "OUTCOME_UNKNOWN");
    }
    result.borrow().as_ref().expect("result ready").response()
}

fn registry_fault(error: RegistryError) -> Response {
    let (status, code) = match error {
        RegistryError::BadId => (StatusCode::BAD_REQUEST, "INVALID_ACTION_ID"),
        RegistryError::Capacity => (StatusCode::SERVICE_UNAVAILABLE, "ACTION_CAPACITY"),
        RegistryError::InFlight => (StatusCode::CONFLICT, "IN_FLIGHT"),
        RegistryError::Expired => (StatusCode::CONFLICT, "ACTION_RECEIPT_EXPIRED"),
        RegistryError::Unconfirmed => (StatusCode::SERVICE_UNAVAILABLE, "ACTION_RECOVERY_REQUIRED"),
    };
    fault(status, code)
}

fn fault(status: StatusCode, code: &'static str) -> Response {
    json_response(status, json!({"code": code}))
}

fn json_response(status: StatusCode, value: impl serde::Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

#[cfg(test)]
#[path = "server/tests.rs"]
mod tests;
