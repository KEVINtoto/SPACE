use std::collections::HashSet;

use agent_sandbox_protocol::{
    RunCodeInput,
    guest::MAX_COMPUTER_FRAME_BYTES,
    policy::{BatchSizeError, MAX_BATCH_BYTES, MAX_FILE_BYTES, base64_size},
    tools::{CodeInputError, DEFAULT_CWD},
};
use agent_space_client::{
    models::{CreateSandboxRequest, MetadataValue, SandboxResources},
    network_policy::NetworkPolicyV1,
};
use serde_json::json;

use crate::{ConfigError, GatewayConfig, GatewayError, workspace::SandboxRole};

pub(crate) const SCRIPT_DIR: &str = "/home/user/workspace/.agent-run";
pub(crate) const IMPORT_DIR: &str = "/home/user/workspace/artifacts";
const WORKSPACE_COMPONENTS: &[&str] = &["home", "user", "workspace"];

#[derive(Clone)]
pub struct GatewayPolicy {
    pub egress: NetworkPolicyV1,
    pub ui_egress: Option<NetworkPolicyV1>,
    pub resources: SandboxResources,
    pub sample_sandbox_stats: bool,
}

impl Default for GatewayPolicy {
    fn default() -> Self {
        Self {
            egress: NetworkPolicyV1::deny_all(),
            ui_egress: None,
            resources: SandboxResources::default(),
            sample_sandbox_stats: false,
        }
    }
}

impl GatewayPolicy {
    pub(crate) fn create_request(
        &self,
        config: &GatewayConfig,
        id: &str,
        role: SandboxRole,
    ) -> CreateSandboxRequest {
        let template = match role {
            SandboxRole::Unified => None,
            SandboxRole::Code => config.code_template.as_ref(),
            SandboxRole::Ui => config.ui_template.as_ref(),
        }
        .unwrap_or(&config.template)
        .clone();
        CreateSandboxRequest {
            template,
            metadata: [
                (
                    "agent_workspace".to_owned(),
                    MetadataValue::String(id.to_owned()),
                ),
                (
                    "agent_role".to_owned(),
                    MetadataValue::String(role.as_str().to_owned()),
                ),
            ]
            .into(),
            resources: Some(self.resources.clone()),
            network_policy: Some(self.egress_for(role).clone()),
            auto_lifecycle: (!config.auto_idle_lifecycle_enabled).then(|| json!({})),
            ..Default::default()
        }
    }

    pub(crate) fn egress_for(&self, role: SandboxRole) -> &NetworkPolicyV1 {
        match role {
            SandboxRole::Ui => self.ui_egress.as_ref().unwrap_or(&self.egress),
            SandboxRole::Code | SandboxRole::Unified => &self.egress,
        }
    }
}

#[derive(Clone)]
pub struct Quotas {
    pub max_workspaces: u32,
    pub max_parallel_calls: usize,
    pub max_output_bytes: usize,
    /// Aggregate bytes per call, independently for artifact import and collection.
    pub max_artifact_bytes: usize,
    pub max_artifacts: usize,
    pub max_frame_bytes: usize,
    pub process_memory_mib: u32,
    pub process_tasks: u32,
}

impl Default for Quotas {
    fn default() -> Self {
        Self {
            max_workspaces: 16,
            max_parallel_calls: 8,
            max_output_bytes: 1024 * 1024,
            max_artifact_bytes: 32 * 1024 * 1024,
            max_artifacts: 32,
            max_frame_bytes: MAX_COMPUTER_FRAME_BYTES,
            process_memory_mib: 8192,
            process_tasks: 256,
        }
    }
}

impl Quotas {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.max_workspaces == 0
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.max_parallel_calls)
            || !(1..=MAX_FILE_BYTES).contains(&self.max_output_bytes)
            || self.max_artifact_bytes == 0
            || !(1..=MAX_COMPUTER_FRAME_BYTES).contains(&self.max_frame_bytes)
            || self.max_artifacts == 0
            || self.process_memory_mib == 0
            || self.process_tasks == 0
        {
            return Err(ConfigError::Invalid("gateway quotas"));
        }
        Ok(())
    }
}

pub(crate) struct CodePaths {
    pub cwd: String,
    pub files: Vec<String>,
    pub imports: Vec<String>,
    pub collections: Vec<String>,
    pub input_bytes: u64,
}

impl CodePaths {
    pub(crate) fn validate(input: &RunCodeInput, quotas: &Quotas) -> Result<Self, GatewayError> {
        input.validate().map_err(|error| match error {
            CodeInputError::CodeTooLarge
            | CodeInputError::Files(BatchSizeError::TooLarge | BatchSizeError::TooManyEntries) => {
                GatewayError::Quota("source or batch upload exceeds the SPACE limit")
            }
            _ => GatewayError::Invalid("invalid run_code input"),
        })?;
        if input.import_artifacts.len() > quotas.max_artifacts
            || input.collect_artifacts.len() > quotas.max_artifacts
        {
            return Err(GatewayError::Quota("too many artifacts for a single call"));
        }
        validate_env(input)?;
        let cwd = workspace_path(DEFAULT_CWD, &input.cwd)?;
        let mut written = HashSet::new();
        let mut input_bytes = input.code.len();
        let mut batch_bytes = 0;
        let mut files = Vec::with_capacity(input.files.len());
        for file in &input.files {
            let path = workspace_path(&cwd, &file.path)?;
            let size = base64_size(&file.data_base64, MAX_BATCH_BYTES)
                .map_err(|_| GatewayError::Invalid("invalid input file encoding"))?;
            batch_bytes += path.len() + size;
            if batch_bytes > MAX_BATCH_BYTES {
                return Err(GatewayError::Quota(
                    "file data and normalized paths exceed the SPACE batch limit",
                ));
            }
            input_bytes += size;
            if !written.insert(path.clone()) {
                return Err(GatewayError::Invalid("duplicate input file path"));
            }
            files.push(path);
        }
        let mut imports = Vec::with_capacity(input.import_artifacts.len());
        for item in &input.import_artifacts {
            let relative = item.path.as_deref().unwrap_or(&item.artifact_id);
            if relative.starts_with('/') {
                return Err(GatewayError::Invalid(
                    "artifact import paths must be relative",
                ));
            }
            let path = workspace_path(IMPORT_DIR, relative)?;
            if !path.starts_with(&format!("{IMPORT_DIR}/")) || !written.insert(path.clone()) {
                return Err(GatewayError::Invalid(
                    "invalid or duplicate artifact import path",
                ));
            }
            imports.push(path);
        }
        let collections = input
            .collect_artifacts
            .iter()
            .map(|path| workspace_path(&cwd, path))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            cwd,
            files,
            imports,
            collections,
            input_bytes: input_bytes as u64,
        })
    }
}

fn workspace_path(base: &str, value: &str) -> Result<String, GatewayError> {
    if value.is_empty()
        || value.len() > 4096
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return Err(GatewayError::Invalid("invalid guest path"));
    }
    let mut parts = Vec::new();
    if !value.starts_with('/') {
        parts.extend(base.split('/').filter(|part| !part.is_empty()));
    }
    for part in value.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                return Err(GatewayError::Policy(
                    "path traversal is outside the workspace policy",
                ));
            }
            part => parts.push(part),
        }
    }
    if !parts.starts_with(WORKSPACE_COMPONENTS) || parts.get(3) == Some(&".agent-run") {
        return Err(GatewayError::Policy(
            "guest paths must stay in the public workspace",
        ));
    }
    let path = format!("/{}", parts.join("/"));
    if path.len() > 4096 {
        return Err(GatewayError::Invalid("normalized guest path is too long"));
    }
    Ok(path)
}

fn validate_env(input: &RunCodeInput) -> Result<(), GatewayError> {
    let mut bytes = 0;
    for (name, value) in &input.env {
        let mut chars = name.bytes();
        let first = chars
            .next()
            .is_some_and(|char| char.is_ascii_alphabetic() || char == b'_');
        if !first
            || !chars.all(|char| char.is_ascii_alphanumeric() || char == b'_')
            || name.len() > 128
            || value.len() > 8192
            || value.contains('\0')
        {
            return Err(GatewayError::Invalid("invalid command environment entry"));
        }
        bytes += name.len() + value.len();
    }
    if input.env.len() > 256 || bytes > 65536 {
        return Err(GatewayError::Quota(
            "command environment exceeds the SPACE limit",
        ));
    }
    Ok(())
}

pub(crate) fn decode_run_code(value: serde_json::Value) -> Result<RunCodeInput, GatewayError> {
    if value
        .get("code")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|code| code.len() > MAX_FILE_BYTES)
    {
        return Err(GatewayError::Quota(
            "source exceeds the SPACE single-file limit",
        ));
    }
    if let Some(files) = value.get("files").and_then(serde_json::Value::as_array) {
        let pairs = files.iter().filter_map(|file| {
            Some((
                file.get("path")?.as_str()?,
                file.get("data_base64")?.as_str()?,
            ))
        });
        if matches!(
            agent_sandbox_protocol::policy::batch_size(pairs),
            Err(BatchSizeError::TooLarge | BatchSizeError::TooManyEntries)
        ) {
            return Err(GatewayError::Quota("file batch exceeds the SPACE limit"));
        }
    }
    serde_json::from_value(value).map_err(|_| GatewayError::Invalid("invalid run_code input"))
}
