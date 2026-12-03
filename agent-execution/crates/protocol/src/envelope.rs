use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ToolError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactImport {
    pub artifact_id: String,
    /// Optional path relative to the tool's artifact import directory.
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub sha256: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    Indeterminate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCallResponse {
    pub call_id: String,
    pub session_id: String,
    pub workspace_id: String,
    /// Null when admission or sandbox creation failed before a sandbox existed.
    pub sandbox_id: Option<String>,
    pub status: ToolCallStatus,
    pub result: Value,
    pub artifacts: Vec<ArtifactRef>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub redacted_on_replay: bool,
    pub error: Option<ToolError>,
    pub usage: ToolUsage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolUsage {
    pub wall_ms: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    /// Cumulative sandbox counters sampled during the call.
    pub sandbox_snapshot: Option<SandboxUsageSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SandboxUsageSnapshot {
    pub cpu_usage_usec: u64,
    pub memory_current: u64,
    pub network_tx_bytes: u64,
    pub network_rx_bytes: u64,
}
