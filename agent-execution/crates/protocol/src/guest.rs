//! Private protocol between the gateway and a provisioned guest service.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{BrowserAction, ToolError};

pub const GUEST_TOKEN_HEADER: &str = "x-agent-guest-token";
pub const GUEST_TOKEN_FILE: &str = "/run/agentui/guest.token";
pub const BRIDGE_REQUEST_DIR: &str = "/run/agentui/req";
pub const BRIDGE_RESPONSE_DIR: &str = "/run/agentui/resp";
pub const BRIDGE_INLINE_BYTES: usize = 64 * 1024;
pub const BRIDGE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const BROWSER_DOWNLOADS_DIR: &str = "/var/lib/agentbrowser/downloads";
pub const BROWSER_UPLOADS_DIR: &str = "/var/lib/agentbrowser/uploads";

#[derive(Clone, Copy)]
pub enum BridgeFileKind {
    Request,
    Response,
}

pub fn bridge_file_id(path: &str, kind: BridgeFileKind) -> Option<Uuid> {
    let (directory, prefix) = match kind {
        BridgeFileKind::Request => (BRIDGE_REQUEST_DIR, "req_"),
        BridgeFileKind::Response => (BRIDGE_RESPONSE_DIR, "resp_"),
    };
    let name = path
        .strip_prefix(directory)?
        .strip_prefix('/')?
        .strip_prefix(prefix)?
        .strip_suffix(".json")?;
    let id: Uuid = name.parse().ok()?;
    (id.get_version_num() == 7 && name == id.to_string()).then_some(id)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeReply {
    pub status_code: u16,
    pub body: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeFile {
    pub response_file: String,
    pub sha256: String,
    pub size_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserActionRequest {
    pub action_id: Uuid,
    pub boot_id: Uuid,
    pub policy_version: String,
    pub context_id: Option<String>,
    pub page_id: Option<String>,
    pub timeout_ms: u64,
    #[serde(flatten)]
    pub action: BrowserAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserActionResponse {
    pub context_id: Option<String>,
    pub page_id: Option<String>,
    pub result: Value,
    pub artifacts: Vec<BrowserArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserArtifact {
    Screenshot { data_base64: String },
    Download { file_id: String, name: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub action_id: Uuid,
    pub boot_id: Uuid,
    #[serde(flatten)]
    pub outcome: ActionOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ActionOutcome {
    Succeeded { response: BrowserActionResponse },
    Failed { error: ToolError },
    NotFound,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthState {
    pub ok: bool,
    pub policy_version: Option<String>,
    pub boot_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserPolicy {
    pub version: String,
    pub egress: Value,
}
