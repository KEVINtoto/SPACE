use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolError {
    pub code: ToolErrorCode,
    pub message: String,
    pub retryable: bool,
    pub details: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ToolErrorCode {
    StaleFrame,
    Timeout,
    Cancelled,
    IdempotencyConflict,
    InFlight,
    OutcomeUnknown,
    SessionExpired,
    PolicyDenied,
    QuotaExceeded,
    SandboxUnavailable,
    GuestError,
    InvalidInput,
}
