use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactImport {
    pub artifact_id: String,
    /// Optional path relative to the tool's artifact import directory.
    pub path: Option<String>,
}
