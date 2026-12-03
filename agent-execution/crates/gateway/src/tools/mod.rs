mod run_browser;
mod run_code;
mod run_computer;
mod ui;

use agent_sandbox_protocol::{RunBrowserInput, RunCodeInput, RunComputerInput};
use serde_json::Value;

use crate::{GatewayError, policy::decode_run_code};

pub(crate) use run_browser::{safe_component, url_origin};
pub(crate) use run_code::stopped_before_start;
pub(crate) use ui::interrupted_ui_call;

pub(crate) enum ToolInput {
    Code(RunCodeInput),
    Browser(RunBrowserInput),
    Computer(RunComputerInput),
}

impl ToolInput {
    pub fn decode(name: &str, value: Value) -> Result<Self, GatewayError> {
        match name {
            "run_code" => decode_run_code(value).map(Self::Code),
            "run_browser" => serde_json::from_value(value)
                .map(Self::Browser)
                .map_err(|_| GatewayError::Invalid("invalid run_browser input")),
            "run_computer" => serde_json::from_value(value)
                .map(Self::Computer)
                .map_err(|_| GatewayError::Invalid("invalid run_computer input")),
            _ => Err(GatewayError::Invalid("unsupported tool")),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Code(_) => "run_code",
            Self::Browser(_) => "run_browser",
            Self::Computer(_) => "run_computer",
        }
    }

    pub fn session(&self) -> &str {
        match self {
            Self::Code(input) => &input.session_id,
            Self::Browser(input) => &input.session_id,
            Self::Computer(input) => &input.session_id,
        }
    }

    pub fn call_id(&mut self) -> &mut Option<String> {
        match self {
            Self::Code(input) => &mut input.call_id,
            Self::Browser(input) => &mut input.call_id,
            Self::Computer(input) => &mut input.call_id,
        }
    }
}
