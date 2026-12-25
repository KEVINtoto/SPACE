//! Private protocol between the gateway and a provisioned guest service.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    BrowserAction, ComputerAction, FrameCaptureOptions, FrameFenceMode, FrameToken, ToolError,
};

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
pub struct ActionReceipt<T = BrowserActionResponse> {
    pub action_id: Uuid,
    pub boot_id: Uuid,
    #[serde(flatten)]
    pub outcome: ActionOutcome<T>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ActionOutcome<T = BrowserActionResponse> {
    Succeeded { response: T },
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

pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
pub const MAX_COMPUTER_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_COMPUTER_FRAMES: u32 = 10;
pub const MIN_COMPUTER_INTERVAL_MS: u64 = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputerActionRequest {
    pub action_id: Uuid,
    pub boot_id: Uuid,
    pub expected_frame_id: Option<FrameToken>,
    pub frame_fence: FrameFenceMode,
    pub capture: FrameCaptureOptions,
    pub settle_timeout_ms: u64,
    pub interval_ms: u64,
    pub max_frames: u32,
    pub max_frame_bytes: usize,
    pub timeout_ms: u64,
    #[serde(flatten)]
    pub action: ComputerAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputerActionResponse {
    pub result: ComputerResult,
    pub frames: Vec<ComputerFrame>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ComputerResult {
    pub frame_id: Option<FrameToken>,
    pub settled: Option<bool>,
    pub diff_ratio: Option<f64>,
    pub changed_bbox: Option<FrameBounds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWindow {
    pub id: u32,
    pub title: String,
    pub bounds: FrameBounds,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputerFrame {
    pub frame_id: FrameToken,
    pub width: u32,
    pub height: u32,
    pub active_window: Option<ActiveWindow>,
    pub data_base64: String,
}

impl ComputerActionRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=crate::policy::MAX_TIMEOUT_MS).contains(&self.timeout_ms)
            || self.settle_timeout_ms > crate::policy::MAX_TIMEOUT_MS
            || !(MIN_COMPUTER_INTERVAL_MS..=crate::policy::MAX_TIMEOUT_MS)
                .contains(&self.interval_ms)
            || !(1..=MAX_COMPUTER_FRAMES).contains(&self.max_frames)
            || !(1..=MAX_COMPUTER_FRAME_BYTES).contains(&self.max_frame_bytes)
        {
            return Err("invalid computer capture limits");
        }
        let valid = match &self.action {
            ComputerAction::Type { text, delay_ms, .. } => {
                text.len() <= MAX_CLIPBOARD_BYTES && *delay_ms <= crate::policy::MAX_TIMEOUT_MS
            }
            ComputerAction::ClipboardWrite { text } => text.len() <= MAX_CLIPBOARD_BYTES,
            ComputerAction::Key {
                repeat, hold_ms, ..
            }
            | ComputerAction::KeyCombo {
                repeat, hold_ms, ..
            } => (1..=100).contains(repeat) && *hold_ms <= crate::policy::MAX_TIMEOUT_MS,
            ComputerAction::Scroll { dx, dy, .. } => {
                dx.unsigned_abs() <= 10_000 && dy.unsigned_abs() <= 10_000
            }
            ComputerAction::Wait { duration_ms } => *duration_ms <= crate::policy::MAX_TIMEOUT_MS,
            _ => true,
        };
        if !valid {
            return Err("computer action exceeds its input limits");
        }
        Ok(())
    }
}
