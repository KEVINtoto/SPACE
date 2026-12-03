use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceTopology {
    #[default]
    Unified,
    IsolatedByTool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallState {
    /// Persisted before any request that can mutate SPACE or the guest.
    Admitted,
    /// Such a request may have been sent. Recovery must never resend it blindly.
    Dispatched,
    CancelRequested,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    Indeterminate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceLifecycle {
    Creating,
    Active,
    Draining,
    Paused,
    Suspended,
    Deleting,
    Deleted,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProcessOutcome {
    Exited(i32),
    Signaled(i32),
    TimedOut(Option<i32>),
    Unknown,
}
