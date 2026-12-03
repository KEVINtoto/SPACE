use std::{
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use agent_guest_ctl::service::{
    Actions, Admission, Cancellation, StoredReceipt, authenticate, failed, fault, json_response,
    registry_fault, wait_result,
};
use agent_sandbox_protocol::{
    ToolErrorCode,
    guest::{
        ActionOutcome, AuthState, ComputerActionRequest, ComputerActionResponse,
        MAX_CLIPBOARD_BYTES,
    },
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::Response,
    routing::{get, post},
};
use futures_util::FutureExt;
use serde_json::json;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::backend::{ComputerBackend, invalid};

struct Server {
    backend: Arc<dyn ComputerBackend>,
    boot_id: Uuid,
    actions: Mutex<Actions>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
}

pub fn router(
    backend: Arc<dyn ComputerBackend>,
    boot_id: Uuid,
    token_file: PathBuf,
    shutdown: CancellationToken,
    tasks: TaskTracker,
) -> Router {
    let server = Arc::new(Server {
        backend,
        boot_id,
        actions: Mutex::new(Actions::new(boot_id)),
        shutdown,
        tasks,
    });
    let protected = Router::new()
        .route("/auth/verify", get(verify))
        .route("/computer/action", post(action))
        .route("/actions/{id_and_operation}", post(cancel))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::from_fn_with_state(token_file, authenticate));
    Router::new()
        .route("/healthz", get(health))
        .nest("/v1", protected)
        .layer(DefaultBodyLimit::max(6 * MAX_CLIPBOARD_BYTES + 4096))
        .with_state(server)
}

async fn health(State(server): State<Arc<Server>>) -> Response {
    if server.shutdown.is_cancelled() || !server.backend.ready() {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "COMPUTER_NOT_READY");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

async fn verify(State(server): State<Arc<Server>>) -> Response {
    json_response(
        StatusCode::OK,
        AuthState {
            ok: true,
            policy_version: None,
            boot_id: server.boot_id,
        },
    )
}

async fn action(
    State(server): State<Arc<Server>>,
    body: Result<Json<ComputerActionRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(request) => request,
        Err(error) => return fault(error.status(), "INVALID_ACTION"),
    };
    if request.boot_id != server.boot_id {
        return fault(StatusCode::CONFLICT, "BOOT_CHANGED");
    }
    if server.shutdown.is_cancelled() || !server.backend.ready() {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "COMPUTER_NOT_READY");
    }
    let id = request.action_id;
    let admission = server
        .actions
        .lock()
        .expect("action registry")
        .start(id, &server.shutdown);
    match admission {
        Ok(Admission::Finished(result)) => result.response(),
        Ok(Admission::Started(cancel, result)) => {
            let worker = server.clone();
            server.tasks.spawn(async move {
                let outcome: ActionOutcome<ComputerActionResponse> =
                    if let Err(message) = request.validate() {
                        ActionOutcome::Failed {
                            error: invalid(message),
                        }
                    } else {
                        match AssertUnwindSafe(worker.backend.execute(request, cancel))
                            .catch_unwind()
                            .await
                        {
                            Ok(Ok(response)) => ActionOutcome::Succeeded { response },
                            Ok(Err(error)) => ActionOutcome::Failed { error },
                            Err(_) => failed(
                                ToolErrorCode::OutcomeUnknown,
                                "computer action supervisor failed",
                            ),
                        }
                    };
                let receipt = StoredReceipt::new(worker.boot_id, id, outcome);
                worker
                    .actions
                    .lock()
                    .expect("action registry")
                    .finish(id, receipt);
            });
            wait_result(result).await
        }
        Err(error) => registry_fault(error),
    }
}

async fn cancel(State(server): State<Arc<Server>>, Path(path): Path<String>) -> Response {
    let Some(id) = path
        .strip_suffix(":cancel")
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return fault(StatusCode::BAD_REQUEST, "INVALID_ACTION_ID");
    };
    let cancellation = server.actions.lock().expect("action registry").cancel(id);
    match cancellation {
        Ok(Cancellation::Wait(result)) => wait_result(result).await,
        Ok(Cancellation::Finished(result)) => result.response(),
        Err(error) => registry_fault(error),
    }
}
