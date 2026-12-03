//! Native wire types, independent of the SPACE server workspace.

use std::{collections::BTreeMap, fmt, time::Duration};

use agent_sandbox_protocol::policy::{self, MAX_FILE_BYTES};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, network_policy::NetworkPolicyV1};

pub const MAX_ARGV_BYTES: usize = 256 * 1024;
pub const MAX_ARGV_ENTRIES: usize = 4096;
pub use policy::MAX_BATCH_ENTRIES as MAX_WRITE_BATCH_ENTRIES;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeKind {
    #[serde(alias = "fc")]
    Firecracker,
    #[serde(alias = "ch")]
    CloudHypervisor,
    #[serde(alias = "gv")]
    Gvisor,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxResources {
    pub vcpu: Option<u32>,
    pub memory_mib: Option<u32>,
    pub disk_mib: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetadataValue {
    String(String),
    Number(i64),
    Bool(bool),
}

pub type Metadata = BTreeMap<String, MetadataValue>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateSandboxRequest {
    pub template: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: Metadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<SandboxResources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_policy: Option<NetworkPolicyV1>,
    /// Native incubating policy document. An empty object explicitly disables it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_lifecycle: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_action: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateSandboxRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Metadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<SandboxResources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_policy: Option<SandboxNetworkPolicyPatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_lifecycle: Option<SandboxAutoLifecyclePatch>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SandboxNetworkPolicyPatch {
    Set { policy: NetworkPolicyV1 },
    InheritTemplateDefault,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SandboxAutoLifecyclePatch {
    Set { policy: Value },
    InheritTemplateDefault,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Creating,
    Stopped,
    Starting,
    Running,
    Pausing,
    Paused,
    Resuming,
    Suspending,
    Suspended,
    Restoring,
    Migrating,
    Stopping,
    Failed,
    Deleting,
    Deleted,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxAction {
    Pause,
    Suspend,
    Wake,
    Start,
    Stop,
    Resume,
    Restore,
    Delete,
    #[serde(other)]
    Unknown,
}

impl SandboxAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Suspend => "suspend",
            Self::Wake => "wake",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Resume => "resume",
            Self::Restore => "restore",
            Self::Delete => "delete",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxCondition {
    pub condition_type: String,
    pub status: String,
    pub reason: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sandbox {
    pub id: String,
    pub name: Option<String>,
    pub state: SandboxState,
    pub failure_code: Option<String>,
    pub conditions: Vec<SandboxCondition>,
    pub template: Option<String>,
    pub template_digest: Option<String>,
    pub resources: SandboxResources,
    pub metadata: Metadata,
    pub expires_at: Option<Timestamp>,
    pub idle_timeout: Option<String>,
    pub idle_action: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxStats {
    pub sandbox_id: String,
    pub cpu_max: String,
    pub memory_max: u64,
    pub memory_current: u64,
    pub pids_max: u64,
    pub pids_current: u64,
    pub cpu_usage_usec: u64,
    pub network_tx_bytes: u64,
    pub network_rx_bytes: u64,
    pub net_gateway_reachable: bool,
    pub tcp_active_connections: u64,
    pub tcp_total_connections: u64,
    pub tcp_denied_connections: u64,
    pub udp_active_mappings: u64,
    pub bytes_forwarded: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SandboxOperationResponse {
    pub operation_id: String,
    pub sandbox_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<OperationRecord>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Canceled,
    Expired,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OperationResult {
    Sandbox {
        sandbox_id: String,
        state: SandboxState,
        action: Option<SandboxAction>,
        controller_response: Option<Value>,
    },
    Template {
        template: String,
        state: String,
    },
    Session {
        session_id: String,
        sandbox_id: String,
        kind: SessionKind,
    },
    Fork {
        results: Vec<Value>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub id: String,
    pub kind: String,
    pub state: OperationState,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub progress_message: String,
    pub terminal_error_code: Option<String>,
    pub terminal_error: Option<Value>,
    pub result: Option<OperationResult>,
    pub created_at: Timestamp,
    pub started_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
    pub updated_at: Timestamp,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageQuery {
    pub cursor: Option<String>,
    pub limit: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Page<T> {
    pub data: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CreateCommandRequest {
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pty: Option<TerminalSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// A positive SPACE compact duration, for example "30s" or "1.5m".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
}

impl CreateCommandRequest {
    pub fn validate(&self) -> Result<(), Error> {
        let argv_bytes = self
            .command
            .iter()
            .map(|arg| arg.len().saturating_add(1))
            .fold(0usize, usize::saturating_add);
        if self.command.is_empty()
            || self.command.len() > MAX_ARGV_ENTRIES
            || argv_bytes > MAX_ARGV_BYTES
            || self.command.iter().any(|arg| arg.contains('\0'))
        {
            return Err(Error::InvalidInput(
                "command argv must have 1–4096 NUL-free arguments and fit in 256 KiB including separators",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Exited,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessExitStatus {
    Exited,
    Signaled,
    TimedOut,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Process {
    pub process_id: String,
    pub pid: u32,
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub user: Option<String>,
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ProcessState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<ProcessExitStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessSignalRequest {
    pub signal: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MutationResponse {
    pub ok: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub session_id: String,
    pub process_id: String,
    pub sandbox_id: String,
    pub state: SessionState,
    pub attach: Option<AttachInfo>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub expires_at: Option<Timestamp>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub sandbox_id: String,
    pub kind: SessionKind,
    pub state: SessionState,
    pub reconnect_count: u64,
    pub last_reconnect_reason: Option<String>,
    pub scopes: Vec<String>,
    pub target_port: Option<u16>,
    pub target_protocol: Option<String>,
    pub target_path: Option<String>,
    pub attach: Option<AttachInfo>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub expires_at: Option<Timestamp>,
}

impl Session {
    pub fn needs_renewal_at(&self, now: Timestamp, margin: Duration) -> bool {
        let expires_soon = |expiry: Timestamp| {
            !Duration::try_from(expiry.duration_since(now))
                .is_ok_and(|remaining| remaining > margin)
        };
        !matches!(self.state, SessionState::Pending | SessionState::Open)
            || self.expires_at.is_some_and(expires_soon)
            || self
                .attach
                .as_ref()
                .is_none_or(|attach| expires_soon(attach.expires_at))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Terminal,
    Process,
    FileWatch,
    Port,
    Protocol,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Pending,
    Attaching,
    Open,
    Reconnecting,
    Closing,
    Closed,
    Revoked,
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortProtocol {
    Http,
    Tcp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CreatePortSessionRequest {
    pub port: u16,
    pub protocol: PortProtocol,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct AttachInfo {
    pub url: String,
    pub events_url: Option<String>,
    pub token: String,
    pub expires_at: Timestamp,
    pub token_transport: Vec<String>,
}

impl fmt::Debug for AttachInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AttachInfo")
            .field("expires_at", &self.expires_at)
            .field("token_transport", &self.token_transport)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileStatRequest {
    pub path: String,
    pub user: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileListRequest {
    pub path: String,
    pub depth: Option<u32>,
    pub user: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileReadRequest {
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    pub length: u64,
    pub user: Option<String>,
}

impl FileReadRequest {
    pub fn validate(&self) -> Result<(), Error> {
        if !(1..=MAX_FILE_BYTES as u64).contains(&self.length) {
            return Err(Error::InvalidInput(
                "file read length must be between 1 byte and 16 MiB",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileWriteRequest {
    pub path: String,
    pub data_base64: String,
    #[serde(default)]
    pub append: bool,
    pub user: Option<String>,
    #[serde(default)]
    pub parents: bool,
}

impl FileWriteRequest {
    pub fn validate(&self) -> Result<(), Error> {
        policy::base64_size(&self.data_base64, MAX_FILE_BYTES)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileWriteBatchEntry {
    pub path: String,
    pub data_base64: String,
    #[serde(default)]
    pub append: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileWriteBatchRequest {
    pub entries: Vec<FileWriteBatchEntry>,
    pub user: Option<String>,
    #[serde(default)]
    pub parents: bool,
}

impl FileWriteBatchRequest {
    pub fn validate(&self) -> Result<(), Error> {
        if self.parents && self.entries.iter().any(|entry| entry.append) {
            return Err(Error::InvalidInput("parents cannot be used with append"));
        }
        policy::batch_size(
            self.entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry.data_base64.as_str())),
        )?;
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileMkdirRequest {
    pub path: String,
    #[serde(default = "default_true")]
    pub parents: bool,
    pub user: Option<String>,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileRemoveRequest {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    pub user: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileRenameRequest {
    pub old_path: String,
    pub new_path: String,
    pub user: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileType {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub name: String,
    pub file_type: FileType,
    pub size_bytes: u64,
    pub mode: u32,
    pub modified_at: Option<String>,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub symlink_target: Option<String>,
    pub link_count: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileStatResponse {
    pub entry: FileInfo,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileListResponse {
    pub entries: Vec<FileInfo>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileWriteResponse {
    pub bytes_written: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileWriteBatchResponse {
    pub files_written: u64,
}
