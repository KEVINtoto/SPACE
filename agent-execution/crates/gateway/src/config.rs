use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use agent_sandbox_protocol::{WorkspaceTopology, policy::BusyPolicy};
use base64::{Engine, engine::general_purpose::STANDARD};

use crate::{GatewayPolicy, HttpAuth, Quotas, ReplayOptions};

#[derive(Clone)]
pub struct GatewayConfig {
    pub data_dir: PathBuf,
    pub topology: WorkspaceTopology,
    pub template: String,
    pub code_template: Option<String>,
    pub ui_template: Option<String>,
    pub policy: GatewayPolicy,
    pub quotas: Quotas,
    pub operation_timeout: Duration,
    pub process_control_timeout: Duration,
    pub stop_grace: Duration,
    pub auto_idle_lifecycle_enabled: bool,
    pub replay: Option<ReplayOptions>,
    pub guest_transport: GuestTransportMode,
    pub ui_busy_policy: BusyPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestTransportMode {
    #[default]
    Auto,
    PortSessionOnly,
    CommandBridgeOnly,
}

impl GatewayConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            topology: WorkspaceTopology::Unified,
            template: "code-runtime:latest".to_owned(),
            code_template: None,
            ui_template: None,
            policy: GatewayPolicy::default(),
            quotas: Quotas::default(),
            operation_timeout: Duration::from_secs(135),
            process_control_timeout: Duration::from_secs(5),
            stop_grace: Duration::from_secs(3),
            auto_idle_lifecycle_enabled: false,
            replay: None,
            guest_transport: GuestTransportMode::Auto,
            ui_busy_policy: BusyPolicy::Wait,
        }
    }

    pub fn from_env() -> Result<Self, ConfigError> {
        let mut config = Self::new(
            env::var_os("GATEWAY_DATA_DIR")
                .map_or_else(|| PathBuf::from(".agent-gateway"), PathBuf::from),
        );
        config.topology = match optional("GATEWAY_WORKSPACE_TOPOLOGY")?.as_deref() {
            None | Some("unified") => WorkspaceTopology::Unified,
            Some("isolated_by_tool") => WorkspaceTopology::IsolatedByTool,
            _ => return Err(ConfigError::Invalid("GATEWAY_WORKSPACE_TOPOLOGY")),
        };
        if let Some(template) = optional("SPACE_TEMPLATE")? {
            config.template = template;
        }
        config.code_template = optional("SPACE_CODE_TEMPLATE")?;
        config.ui_template = optional("SPACE_UI_TEMPLATE")?;
        config.guest_transport = match optional("GATEWAY_GUEST_TRANSPORT")?.as_deref() {
            None | Some("auto") => GuestTransportMode::Auto,
            Some("port_session_only") => GuestTransportMode::PortSessionOnly,
            Some("command_bridge_only") => GuestTransportMode::CommandBridgeOnly,
            _ => return Err(ConfigError::Invalid("GATEWAY_GUEST_TRANSPORT")),
        };
        config.ui_busy_policy = match optional("GATEWAY_UI_BUSY_POLICY")?.as_deref() {
            None | Some("wait") => BusyPolicy::Wait,
            Some("reject") => BusyPolicy::Reject,
            _ => return Err(ConfigError::Invalid("GATEWAY_UI_BUSY_POLICY")),
        };
        if let Some(value) = optional("GATEWAY_NETWORK_POLICY")? {
            config.policy.egress = serde_json::from_str(&value)
                .map_err(|_| ConfigError::Invalid("GATEWAY_NETWORK_POLICY"))?;
        }
        if let Some(value) = optional("GATEWAY_UI_NETWORK_POLICY")? {
            config.policy.ui_egress = Some(
                serde_json::from_str(&value)
                    .map_err(|_| ConfigError::Invalid("GATEWAY_UI_NETWORK_POLICY"))?,
            );
        }
        config.policy.sample_sandbox_stats = setting("GATEWAY_SAMPLE_SANDBOX_STATS", false)?;
        config.auto_idle_lifecycle_enabled = setting("GATEWAY_AUTO_IDLE_LIFECYCLE_ENABLED", false)?;
        config.quotas.max_parallel_calls = setting(
            "GATEWAY_MAX_PARALLEL_CALLS",
            config.quotas.max_parallel_calls,
        )?;
        config.quotas.max_workspaces =
            setting("GATEWAY_MAX_WORKSPACES", config.quotas.max_workspaces)?;
        config.quotas.max_output_bytes =
            setting("GATEWAY_MAX_OUTPUT_BYTES", config.quotas.max_output_bytes)?;
        config.quotas.max_artifact_bytes = setting(
            "GATEWAY_MAX_ARTIFACT_BYTES",
            config.quotas.max_artifact_bytes,
        )?;
        config.quotas.max_frame_bytes =
            setting("GATEWAY_MAX_FRAME_BYTES", config.quotas.max_frame_bytes)?;
        config.quotas.process_memory_mib = setting(
            "GATEWAY_PROCESS_MEMORY_MIB",
            config.quotas.process_memory_mib,
        )?;
        config.quotas.process_tasks =
            setting("GATEWAY_PROCESS_TASKS", config.quotas.process_tasks)?;
        if let Some(key) = optional("GATEWAY_REPLAY_KEY")? {
            let key = STANDARD
                .decode(key)
                .ok()
                .and_then(|value| <[u8; 32]>::try_from(value).ok())
                .ok_or(ConfigError::Invalid("GATEWAY_REPLAY_KEY"))?;
            let ttl = Duration::from_secs(setting("GATEWAY_REPLAY_TTL_SECONDS", 3600u64)?);
            config.replay = Some(ReplayOptions::new(key, ttl)?);
        }
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if std::iter::once(self.template.as_str())
            .chain(self.code_template.as_deref())
            .chain(self.ui_template.as_deref())
            .any(|template| {
                template.is_empty()
                    || template.len() > 384
                    || template.chars().any(char::is_control)
            })
        {
            return Err(ConfigError::Invalid("SPACE template reference"));
        }
        self.quotas.validate()?;
        if self.operation_timeout.is_zero() || self.process_control_timeout.is_zero() {
            return Err(ConfigError::Invalid("operation timeouts"));
        }
        Ok(())
    }
}

pub struct ServerConfig {
    pub listen: SocketAddr,
    pub auth: HttpAuth,
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        let listen = setting(
            "GATEWAY_LISTEN",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787),
        )?;
        let tokens =
            optional("GATEWAY_API_TOKENS")?.ok_or(ConfigError::Invalid("GATEWAY_API_TOKENS"))?;
        let origins = optional("GATEWAY_MCP_ORIGINS")?;
        if !listen.ip().is_loopback()
            && (!setting("GATEWAY_BEHIND_TLS_PROXY", false)? || origins.is_none())
        {
            return Err(ConfigError::Invalid(
                "non-loopback HTTP requires an explicit TLS proxy and MCP origins",
            ));
        }
        let origins = origins.unwrap_or_else(|| format!("http://{listen}"));
        let auth = HttpAuth::new(
            tokens.split(',').map(str::trim),
            origins.split(',').map(str::trim),
        )?;
        if !listen.ip().is_loopback() && !auth.all_https() {
            return Err(ConfigError::Invalid(
                "non-loopback MCP origins must use HTTPS",
            ));
        }
        Ok(Self { listen, auth })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid gateway setting: {0}")]
    Invalid(&'static str),
}

fn optional(name: &'static str) -> Result<Option<String>, ConfigError> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(ConfigError::Invalid(name)),
    }
}

fn setting<T: std::str::FromStr>(name: &'static str, default: T) -> Result<T, ConfigError> {
    optional(name)?
        .map(|value| value.parse().map_err(|_| ConfigError::Invalid(name)))
        .transpose()
        .map(|value| value.unwrap_or(default))
}
