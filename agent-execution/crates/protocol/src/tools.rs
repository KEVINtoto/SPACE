use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};

use crate::{
    ArtifactImport, ProcessOutcome,
    policy::{self, BatchSizeError, MAX_BATCH_ENTRIES, MAX_FILE_BYTES, MAX_TIMEOUT_MS},
};

pub const DEFAULT_CWD: &str = "/home/user/workspace";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CodeLanguage {
    Python,
    Shell,
    Node,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunCodeInput {
    pub call_id: Option<String>,
    pub session_id: String,
    pub language: CodeLanguage,
    /// Source code staged as a file. At most 16 MiB of UTF-8.
    #[schemars(length(max = "MAX_FILE_BYTES"))]
    #[serde(deserialize_with = "deserialize_code")]
    pub code: String,
    #[serde(default = "default_cwd")]
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(
        default = "policy::default_timeout_ms",
        deserialize_with = "policy::deserialize_timeout"
    )]
    #[schemars(range(min = 1, max = "MAX_TIMEOUT_MS"))]
    pub timeout_ms: u64,
    /// Input files. The sum of decoded file and path bytes is limited to 3 MiB.
    #[serde(default, deserialize_with = "deserialize_input_files")]
    #[schemars(length(max = "MAX_BATCH_ENTRIES"))]
    pub files: Vec<CodeInputFile>,
    #[serde(default)]
    pub import_artifacts: Vec<ArtifactImport>,
    /// Paths of outputs to collect as artifacts.
    #[serde(default)]
    pub collect_artifacts: Vec<String>,
}

impl RunCodeInput {
    pub fn validate(&self) -> Result<(), CodeInputError> {
        if self.code.len() > MAX_FILE_BYTES {
            return Err(CodeInputError::CodeTooLarge);
        }
        if !(1..=MAX_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err(CodeInputError::InvalidTimeout);
        }
        validate_input_files(&self.files)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CodeInputError {
    #[error("code exceeds 16 MiB of UTF-8")]
    CodeTooLarge,
    #[error("timeout_ms must be between 1 and 120000")]
    InvalidTimeout,
    #[error(transparent)]
    Files(#[from] BatchSizeError),
}

fn deserialize_code<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let code = String::deserialize(de)?;
    if code.len() > MAX_FILE_BYTES {
        return Err(de::Error::custom(CodeInputError::CodeTooLarge));
    }
    Ok(code)
}

fn deserialize_input_files<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<Vec<CodeInputFile>, D::Error> {
    let files = Vec::<CodeInputFile>::deserialize(de)?;
    validate_input_files(&files).map_err(de::Error::custom)?;
    Ok(files)
}

fn validate_input_files(files: &[CodeInputFile]) -> Result<(), BatchSizeError> {
    policy::batch_size(
        files
            .iter()
            .map(|file| (file.path.as_str(), file.data_base64.as_str())),
    )?;
    Ok(())
}

fn default_cwd() -> String {
    DEFAULT_CWD.to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CodeInputFile {
    pub path: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunCodeResult {
    pub outcome: ProcessOutcome,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub output_complete: bool,
    pub truncation_reason: Option<OutputTruncationReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutputTruncationReason {
    ResyncRequired,
    RecoveredExitOnly,
    UpstreamTruncated,
    GatewayLimit,
}
