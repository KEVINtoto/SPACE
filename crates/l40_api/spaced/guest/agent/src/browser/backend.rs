use async_trait::async_trait;
use pplx_space_spaced_guest_ui_model::{
    BrowserActionRequest, BrowserActionResponse, ToolError, ToolErrorCode,
};
use tokio_util::sync::CancellationToken;

#[async_trait]
pub trait BrowserBackend: Send + Sync {
    async fn health(&self) -> Result<(), ToolError>;

    async fn execute(
        &self,
        request: BrowserActionRequest,
        cancel: CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError>;

    async fn release_held_keys(&self) -> Result<(), ToolError>;
}

pub(crate) fn error(code: ToolErrorCode, message: &'static str) -> ToolError {
    ToolError {
        code,
        message: message.into(),
        retryable: matches!(
            code,
            ToolErrorCode::SandboxUnavailable
                | ToolErrorCode::SessionExpired
                | ToolErrorCode::Timeout
        ),
        details: serde_json::Value::Null,
    }
}
