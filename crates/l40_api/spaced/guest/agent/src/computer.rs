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
