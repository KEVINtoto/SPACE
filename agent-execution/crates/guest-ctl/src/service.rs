//! Authentication and action receipts shared by the guest daemons.

mod actions;

use std::path::{Path as FsPath, PathBuf};

use agent_sandbox_protocol::guest::GUEST_TOKEN_HEADER;
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::{fs::File, io::AsyncReadExt};

pub use actions::{
    Actions, Admission, Cancellation, CompletionRx, ReceiptLookup, RegistryError, StoredReceipt,
    failed,
};

pub async fn authenticate(
    State(token_file): State<PathBuf>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = read_token(&token_file).await else {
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

pub async fn wait_result(mut result: CompletionRx) -> Response {
    if result.wait_for(Option::is_some).await.is_err() {
        return fault(StatusCode::SERVICE_UNAVAILABLE, "OUTCOME_UNKNOWN");
    }
    result.borrow().as_ref().expect("result ready").response()
}

pub fn registry_fault(error: RegistryError) -> Response {
    let (status, code) = match error {
        RegistryError::BadId => (StatusCode::BAD_REQUEST, "INVALID_ACTION_ID"),
        RegistryError::Capacity => (StatusCode::SERVICE_UNAVAILABLE, "ACTION_CAPACITY"),
        RegistryError::InFlight => (StatusCode::CONFLICT, "IN_FLIGHT"),
        RegistryError::Expired => (StatusCode::CONFLICT, "ACTION_RECEIPT_EXPIRED"),
        RegistryError::Unconfirmed => (StatusCode::SERVICE_UNAVAILABLE, "ACTION_RECOVERY_REQUIRED"),
    };
    fault(status, code)
}

pub fn fault(status: StatusCode, code: &'static str) -> Response {
    json_response(status, json!({"code": code}))
}

pub fn json_response(status: StatusCode, value: impl serde::Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}
