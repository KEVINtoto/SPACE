mod actions;
mod browser;
mod computer;
mod egress_proxy;
mod run;
mod server;

pub use actions::{Cancellation, ReceiptLookup, RegistryError};
pub use browser::{CdpBrowser, CdpConfig, DefaultBrowserContext};
pub use egress_proxy::PolicyInstallError;
pub use run::{
    AgentUiRunConfig, AgentUiRunError, PRODUCTION_ALLOWED_UID, PRODUCTION_SOCKET_PATH,
    parse_cdp_endpoint, run,
};
pub use server::AgentUiService;

use pplx_space_spaced_guest_ui_model::{ToolError, ToolErrorCode};
use serde_json::Value;

pub(crate) fn error(code: ToolErrorCode, message: &str) -> ToolError {
    ToolError {
        code,
        message: message.to_owned(),
        retryable: false,
        details: Value::Null,
    }
}

pub(crate) fn guest_error(_: impl std::fmt::Debug) -> ToolError {
    error(ToolErrorCode::GuestError, "X11 operation failed")
}

pub(crate) fn invalid(message: &str) -> ToolError {
    error(ToolErrorCode::InvalidInput, message)
}
