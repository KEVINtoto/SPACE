use pplx_space_spaced_guest_ui_model::{
    ComputerActionRequest, ComputerActionResponse, ToolError, ToolErrorCode,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

mod capture;
mod frame;
mod x11;
pub(crate) use frame::{ActiveWindow, FrameBounds, FrameToken, History, RawFrame, Snapshot};
pub(crate) use x11::X11Backend;

/// One ObserveUi capture: a history token plus the raw RGB frame.
pub(crate) struct CapturedObserve {
    pub frame_id: FrameToken,
    pub frame: RawFrame,
}

#[async_trait::async_trait]
pub trait ComputerBackend: Send + Sync {
    fn ready(&self) -> bool;

    /// The transaction includes the frame check, input, capture and any input cleanup.
    async fn execute(
        &self,
        request: ComputerActionRequest,
        cancel: CancellationToken,
    ) -> Result<ComputerActionResponse, ToolError>;
}

pub(crate) fn error(code: ToolErrorCode, message: &str) -> ToolError {
    ToolError {
        code,
        message: message.to_owned(),
        retryable: false,
        details: Value::Null,
    }
}

pub(crate) fn guest_error(_: impl std::fmt::Debug) -> ToolError {
    error(ToolErrorCode::GuestError, "X11 operation failed")
}

pub(crate) fn invalid(message: &str) -> ToolError {
    error(ToolErrorCode::InvalidInput, message)
}
