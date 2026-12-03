use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ArtifactImport,
    policy::{self, MAX_TIMEOUT_MS},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunBrowserInput {
    pub call_id: Option<String>,
    pub session_id: String,
    /// Defaults to the isolated context for the Agent session.
    pub context_id: Option<String>,
    pub page_id: Option<String>,
    #[serde(default)]
    pub import_artifacts: Vec<ArtifactImport>,
    #[serde(
        default = "policy::default_timeout_ms",
        deserialize_with = "policy::deserialize_timeout"
    )]
    #[schemars(range(min = 1, max = "MAX_TIMEOUT_MS"))]
    pub timeout_ms: u64,
    #[serde(flatten)]
    pub action: BrowserAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BrowserAction {
    CreateContext {
        viewport: Option<Viewport>,
    },
    CloseContext,
    NewTab {
        viewport: Option<Viewport>,
    },
    Navigate {
        url: String,
    },
    Click {
        selector: String,
    },
    Type {
        selector: String,
        text: String,
        #[serde(default)]
        mode: BrowserTypeMode,
        #[serde(default)]
        delay_ms: u64,
        #[serde(default)]
        clear_first: bool,
        #[serde(default)]
        submit: bool,
    },
    Select {
        selector: String,
        values: Vec<String>,
    },
    Press {
        key: String,
        selector: Option<String>,
    },
    KeyCombo {
        key: String,
        selector: Option<String>,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    Scroll {
        dx: i32,
        dy: i32,
        selector: Option<String>,
    },
    Evaluate {
        expression: String,
    },
    Screenshot {
        #[serde(default)]
        full_page: bool,
    },
    Snapshot,
    Wait {
        selector: Option<String>,
        duration_ms: Option<u64>,
    },
    Download {
        selector: String,
    },
    ListDownloads,
    ExportStorageState,
    ImportStorageState {
        storage_state: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserTypeMode {
    #[default]
    Auto,
    Keystroke,
    InsertText,
}
