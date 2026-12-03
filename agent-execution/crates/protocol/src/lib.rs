//! Shared tool inputs, results, and lifecycle vocabulary for Agent execution.

pub mod browser;
pub mod computer;
pub mod envelope;
pub mod error;
pub mod guest;
pub mod policy;
pub mod tools;
pub mod workspace;

pub use browser::{BrowserAction, RunBrowserInput};
pub use computer::{
    ComputerAction, FrameCaptureOptions, FrameFenceMode, FrameToken, RunComputerInput,
};
pub use envelope::{ArtifactImport, ArtifactRef, ToolCallResponse, ToolCallStatus, ToolUsage};
pub use error::{ToolError, ToolErrorCode};
pub use tools::{RunCodeInput, RunCodeResult};
pub use workspace::{ProcessOutcome, ToolCallState, WorkspaceLifecycle, WorkspaceTopology};

#[cfg(test)]
mod tests;
