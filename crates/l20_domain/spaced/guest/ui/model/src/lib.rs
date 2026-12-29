use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod artifact;
mod browser;
mod computer;
mod error;
mod frame;
mod guest;
mod policy;
pub use artifact::ArtifactImport;
pub use browser::{BrowserAction, BrowserTypeMode, Viewport};
pub use computer::{
    ComputerAction, ComputerTypeMode, FrameCaptureOptions, FrameFenceMode, MouseButton, Point,
};
pub use error::{ToolError, ToolErrorCode};
pub use frame::FrameToken;
pub use guest::{
    ActionOutcome, ActionReceipt, ActiveWindow, BRIDGE_MAX_BYTES, BROWSER_DOWNLOADS_DIR,
    BrowserActionRequest, BrowserActionResponse, BrowserArtifact, BrowserPolicy,
    ComputerActionRequest, ComputerActionResponse, ComputerFrame, ComputerResult, FrameBounds,
    GUEST_TOKEN_HEADER, MAX_CLIPBOARD_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolCallId(Uuid);

impl ToolCallId {
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }

    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActionId(Uuid);

impl ActionId {
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }

    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DesktopGeneration(u64);

impl DesktopGeneration {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests;
