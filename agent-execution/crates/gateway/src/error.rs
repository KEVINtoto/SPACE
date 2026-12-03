use agent_sandbox_protocol::{ToolError, ToolErrorCode};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("requested workspace or call was not found")]
    Missing,
    #[error("the same call ID was used with different input")]
    Conflict,
    #[error("the call is already in flight")]
    InFlight,
    #[error("{0}")]
    Quota(&'static str),
    #[error("{0}")]
    Policy(&'static str),
    #[error("the workspace is busy or unavailable")]
    Unavailable,
    #[error(transparent)]
    Config(#[from] crate::ConfigError),
    #[error("unable to open or update gateway state")]
    State(#[from] crate::store::StoreError),
    #[error("unable to operate on the SPACE sandbox")]
    Space(#[from] agent_space_client::Error),
    #[error("unable to access the artifact")]
    Artifact(#[from] crate::ArtifactError),
    #[error("unable to complete the gateway task")]
    Internal,
}

impl GatewayError {
    pub(crate) fn tool_error(&self) -> ToolError {
        let (code, info, retryable) = match self {
            Self::Invalid(info) => (ToolErrorCode::InvalidInput, *info, false),
            Self::Missing | Self::Artifact(crate::ArtifactError::Missing) => (
                ToolErrorCode::SessionExpired,
                "requested resource was not found",
                false,
            ),
            Self::Conflict => (
                ToolErrorCode::IdempotencyConflict,
                "the same call ID was used with different input",
                false,
            ),
            Self::InFlight => (
                ToolErrorCode::InFlight,
                "the call is already in flight",
                true,
            ),
            Self::Quota(info) => (ToolErrorCode::QuotaExceeded, *info, true),
            Self::Policy(info) => (ToolErrorCode::PolicyDenied, *info, false),
            Self::Unavailable
            | Self::Space(_)
            | Self::State(_)
            | Self::Config(_)
            | Self::Internal => (
                ToolErrorCode::SandboxUnavailable,
                "the workspace or sandbox is unavailable",
                true,
            ),
            Self::Artifact(_) => (
                ToolErrorCode::GuestError,
                "unable to access the artifact",
                false,
            ),
        };
        tool_error(code, info, retryable)
    }
}

pub(crate) fn tool_error(code: ToolErrorCode, message: &str, retryable: bool) -> ToolError {
    ToolError {
        code,
        message: message.to_owned(),
        retryable,
        details: Value::Null,
    }
}

pub(crate) fn redacted_message(code: ToolErrorCode) -> &'static str {
    match code {
        ToolErrorCode::Cancelled => "call cancelled",
        ToolErrorCode::Timeout => "command deadline elapsed",
        ToolErrorCode::OutcomeUnknown => "the recorded call outcome is unknown",
        ToolErrorCode::QuotaExceeded => "a configured quota was exceeded",
        ToolErrorCode::InvalidInput => "invalid tool input",
        ToolErrorCode::PolicyDenied => "the request was denied by policy",
        ToolErrorCode::SandboxUnavailable => "the workspace or sandbox is unavailable",
        ToolErrorCode::GuestError => "guest execution failed",
        ToolErrorCode::SessionExpired | ToolErrorCode::StaleFrame => {
            "the guest session requires recovery"
        }
        ToolErrorCode::InFlight => "the call is already in flight",
        ToolErrorCode::IdempotencyConflict => "the same call ID was used with different input",
    }
}
