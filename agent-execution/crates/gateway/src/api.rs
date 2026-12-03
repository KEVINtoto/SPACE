use std::sync::LazyLock;

use agent_sandbox_protocol::{
    ToolError, ToolErrorCode, WorkspaceTopology,
    policy::{MAX_BATCH_BYTES, MAX_FILE_BYTES},
};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use http::{HeaderMap, StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    Gateway, GatewayError, HttpAuth, RUN_BROWSER_SCHEMA, RUN_CODE_SCHEMA, RUN_COMPUTER_SCHEMA,
    TOOL_RESULT_SCHEMA, WorkspaceAction, error::tool_error, mcp::streamable_http,
    state::validate_id, tools::ToolInput,
};

const MAX_TOOL_BODY: usize = MAX_FILE_BYTES * 6 + (MAX_BATCH_BYTES * 4 / 3) + 2 * 1024 * 1024;

pub fn http_router(gateway: Gateway, auth: HttpAuth) -> Router {
    let mcp = streamable_http(gateway.clone(), auth.hosts(), MAX_TOOL_BODY);
    let protected = Router::new()
        .route(
            "/v1/tools/call",
            post(call_tool).layer(DefaultBodyLimit::max(MAX_TOOL_BODY)),
        )
        .route("/v1/tools/calls/{call_action}", post(cancel_tool))
        .route("/v1/tools/schemas", get(schemas))
        .route("/v1/workspaces", post(create_workspace))
        .route(
            "/v1/workspaces/{workspace}",
            get(get_workspace)
                .post(workspace_action)
                .delete(delete_workspace),
        )
        .route("/v1/artifacts/{artifact}", get(download_artifact))
        .route_service("/mcp", mcp)
        .route_layer(middleware::from_fn_with_state(auth, authenticate));
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(readiness))
        .merge(protected)
        .with_state(gateway)
}

pub(crate) static CODE_SCHEMA: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(RUN_CODE_SCHEMA).expect("generated run_code schema"));
pub(crate) static BROWSER_SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(RUN_BROWSER_SCHEMA).expect("generated run_browser schema")
});
pub(crate) static COMPUTER_SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(RUN_COMPUTER_SCHEMA).expect("generated run_computer schema")
});
pub(crate) static RESULT_SCHEMA: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(TOOL_RESULT_SCHEMA).expect("generated result schema"));

async fn schemas() -> Json<Value> {
    Json(
        json!({ "run_code": &*CODE_SCHEMA, "run_browser": &*BROWSER_SCHEMA, "run_computer": &*COMPUTER_SCHEMA, "tool_result": &*RESULT_SCHEMA }),
    )
}

async fn authenticate(State(auth): State<HttpAuth>, request: Request, next: Next) -> Response {
    if !auth.valid_bearer(request.headers()) {
        let error = tool_error(
            ToolErrorCode::PolicyDenied,
            "valid gateway bearer token required",
            false,
        );
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({"error": error})),
        )
            .into_response();
    }
    if request.uri().path() == "/mcp" && !auth.valid_origin(request.headers()) {
        return ApiError::from(GatewayError::Policy(
            "MCP requires an allowed Origin header",
        ))
        .into_response();
    }
    next.run(request).await
}

async fn readiness(State(gateway): State<Gateway>) -> StatusCode {
    if gateway.ready().await {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[derive(Deserialize)]
struct HttpCall {
    tool: String,
    call_id: Option<String>,
    #[serde(alias = "arguments")]
    input: Value,
}

async fn call_tool(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<HttpCall>,
) -> Result<Response, ApiError> {
    let mut input = ToolInput::decode(&body.tool, body.input)?;
    let mut candidates = headers.get_all("idempotency-key").iter();
    let header = candidates
        .next()
        .map(|value| {
            value
                .to_str()
                .map_err(|_| GatewayError::Invalid("invalid Idempotency-Key"))
        })
        .transpose()?;
    if candidates.next().is_some() {
        return Err(GatewayError::Invalid("multiple Idempotency-Key headers").into());
    }
    let call_id = input.call_id();
    *call_id = reconcile_call_ids(call_id.take(), body.call_id.as_deref(), header)?;
    let response = gateway.run_tool(input, CancellationToken::new()).await?;
    let status = response
        .error
        .as_ref()
        .map_or(StatusCode::OK, |error| code_status(error.code));
    Ok((status, Json(response)).into_response())
}

fn reconcile_call_ids(
    mut input: Option<String>,
    envelope: Option<&str>,
    header: Option<&str>,
) -> Result<Option<String>, GatewayError> {
    for id in envelope.into_iter().chain(header) {
        validate_id(id, "invalid call ID")?;
        match input.as_deref() {
            Some(existing) if existing != id => {
                return Err(GatewayError::Invalid(
                    "call_id and Idempotency-Key must agree",
                ));
            }
            None => input = Some(id.to_owned()),
            _ => {}
        }
    }
    Ok(input)
}

async fn cancel_tool(
    State(gateway): State<Gateway>,
    Path(segment): Path<String>,
) -> Result<Response, ApiError> {
    let id = segment
        .strip_suffix(":cancel")
        .ok_or(GatewayError::Missing)?;
    let result = gateway.cancel_call(id).await?;
    let status = if result.response.is_some() {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(result)).into_response())
}

#[derive(Deserialize)]
struct CreateWorkspace {
    session_id: String,
    topology: Option<WorkspaceTopology>,
}

async fn create_workspace(
    State(gateway): State<Gateway>,
    ApiJson(body): ApiJson<CreateWorkspace>,
) -> Result<Response, ApiError> {
    let workspace = gateway
        .create_workspace(&body.session_id, body.topology)
        .await?;
    Ok((StatusCode::CREATED, Json(workspace)).into_response())
}

async fn get_workspace(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    validate_id(&id, "invalid workspace ID")?;
    Ok(Json(gateway.get_workspace(&id).await?).into_response())
}

async fn workspace_action(
    State(gateway): State<Gateway>,
    Path(segment): Path<String>,
) -> Result<Response, ApiError> {
    let (id, action) = segment.rsplit_once(':').ok_or(GatewayError::Missing)?;
    validate_id(id, "invalid workspace ID")?;
    let action = match action {
        "pause" => WorkspaceAction::Pause,
        "suspend" => WorkspaceAction::Suspend,
        "wake" => WorkspaceAction::Wake,
        _ => return Err(GatewayError::Missing.into()),
    };
    Ok(Json(gateway.workspace_action(id, action).await?).into_response())
}

async fn delete_workspace(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    validate_id(&id, "invalid workspace ID")?;
    Ok(Json(
        gateway
            .workspace_action(&id, WorkspaceAction::Delete)
            .await?,
    )
    .into_response())
}

async fn download_artifact(
    State(gateway): State<Gateway>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let artifact = gateway.get_artifact(&id).await?;
    Response::builder()
        .header(header::CONTENT_TYPE, artifact.reference.mime_type)
        .header(header::CONTENT_LENGTH, artifact.reference.size_bytes)
        .header(header::CONTENT_DISPOSITION, "attachment")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(artifact.data))
        .map_err(|_| GatewayError::Internal.into())
}

pub(crate) fn error_document(error: ToolError) -> Value {
    json!({"error": error})
}

struct ApiError {
    status: StatusCode,
    error: ToolError,
}

impl From<GatewayError> for ApiError {
    fn from(value: GatewayError) -> Self {
        let error = value.tool_error();
        Self {
            status: code_status(error.code),
            error,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(error_document(self.error))).into_response()
    }
}

fn code_status(code: ToolErrorCode) -> StatusCode {
    match code {
        ToolErrorCode::InvalidInput => StatusCode::BAD_REQUEST,
        ToolErrorCode::PolicyDenied => StatusCode::FORBIDDEN,
        ToolErrorCode::SessionExpired => StatusCode::NOT_FOUND,
        ToolErrorCode::IdempotencyConflict
        | ToolErrorCode::InFlight
        | ToolErrorCode::OutcomeUnknown
        | ToolErrorCode::Cancelled
        | ToolErrorCode::StaleFrame => StatusCode::CONFLICT,
        ToolErrorCode::QuotaExceeded => StatusCode::TOO_MANY_REQUESTS,
        ToolErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        ToolErrorCode::SandboxUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        ToolErrorCode::GuestError => StatusCode::UNPROCESSABLE_ENTITY,
    }
}

struct ApiJson<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let Json(value) = Json::<T>::from_request(request, state)
            .await
            .map_err(|error| {
                if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    ApiError {
                        status: StatusCode::PAYLOAD_TOO_LARGE,
                        error: GatewayError::Quota("request body exceeds the gateway limit")
                            .tool_error(),
                    }
                } else {
                    GatewayError::Invalid("invalid JSON tool or workspace request").into()
                }
            })?;
        Ok(Self(value))
    }
}
