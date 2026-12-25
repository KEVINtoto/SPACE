use std::{fmt, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::{FrameToken, policy::{self, MAX_TIMEOUT_MS}};




#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunComputerInput {
    pub call_id: Option<String>,
    pub session_id: String,
    /// Required for input actions when the frame fence is smart or strict.
    pub expected_frame_id: Option<FrameToken>,
    #[serde(default)]
    pub frame_fence: FrameFenceMode,
    #[serde(default)]
    pub capture: FrameCaptureOptions,
    /// Default 1500 ms for the capture modes that wait for a stable frame.
    pub settle_timeout_ms: Option<u64>,
    /// Sampling interval for keyframes.
    pub interval_ms: Option<u64>,
    /// Default 5 frames for keyframe capture.
    pub max_frames: Option<u32>,
    #[serde(
        default = "policy::default_timeout_ms",
        deserialize_with = "policy::deserialize_timeout"
    )]
    #[schemars(range(min = 1, max = "MAX_TIMEOUT_MS"))]
    pub timeout_ms: u64,
    #[serde(flatten)]
    pub action: ComputerAction,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FrameFenceMode {
    #[default]
    Smart,
    Strict,
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FrameCaptureOptions {
    #[default]
    PostActionSettled,
    Keyframes,
    BeforeAndAfter,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ComputerAction {
    Observe,
    Move {
        x: u32,
        y: u32,
    },
    Click {
        x: u32,
        y: u32,
        #[serde(default)]
        button: MouseButton,
    },
    DoubleClick {
        x: u32,
        y: u32,
        #[serde(default)]
        button: MouseButton,
    },
    Drag {
        from: Point,
        to: Point,
        #[serde(default)]
        button: MouseButton,
    },
    Type {
        text: String,
        #[serde(default)]
        mode: ComputerTypeMode,
        #[serde(default)]
        delay_ms: u64,
        paste_shortcut: Option<String>,
        #[serde(default = "default_true")]
        restore_clipboard: bool,
    },
    Key {
        key: String,
        #[serde(default = "once")]
        repeat: u32,
        #[serde(default)]
        hold_ms: u64,
    },
    KeyCombo {
        key: String,
        #[serde(default = "once")]
        repeat: u32,
        #[serde(default)]
        hold_ms: u64,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    Scroll {
        x: u32,
        y: u32,
        dx: i32,
        dy: i32,
    },
    ClipboardRead,
    ClipboardWrite {
        text: String,
    },
    Wait {
        duration_ms: u64,
    },
}

impl ComputerAction {
    pub fn requires_frame_baseline(&self) -> bool {
        !matches!(
            self,
            Self::Observe | Self::ClipboardRead | Self::Wait { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Point {
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComputerTypeMode {
    #[default]
    Auto,
    Keystroke,
    Paste,
}

const fn default_true() -> bool {
    true
}
const fn once() -> u32 {
    1
}
