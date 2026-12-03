mod run_browser;
mod run_code;

use agent_sandbox_protocol::{RunBrowserInput, RunCodeInput};
use serde_json::Value;

use crate::{GatewayError, policy::decode_run_code};

pub(crate) use run_browser::{interrupted_browser_call, safe_component, url_origin};
pub(crate) use run_code::stopped_before_start;

pub(crate) enum ToolInput {
    Code(RunCodeInput),
    Browser(RunBrowserInput),
}

impl ToolInput {
    pub fn decode(name: &str, value: Value) -> Result<Self, GatewayError> {
        match name {
            "run_code" => decode_run_code(value).map(Self::Code),
            "run_browser" => serde_json::from_value(value)
                .map(Self::Browser)
                .map_err(|_| GatewayError::Invalid("invalid run_browser input")),
            _ => Err(GatewayError::Invalid("unsupported tool")),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Code(_) => "run_code",
            Self::Browser(_) => "run_browser",
        }
    }

    pub fn session(&self) -> &str {
        match self {
            Self::Code(input) => &input.session_id,
            Self::Browser(input) => &input.session_id,
        }
    }

    pub fn call_id(&mut self) -> &mut Option<String> {
        match self {
            Self::Code(input) => &mut input.call_id,
            Self::Browser(input) => &mut input.call_id,
        }
    }
}
