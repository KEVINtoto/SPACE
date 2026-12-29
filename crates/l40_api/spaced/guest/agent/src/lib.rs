mod actions;
mod browser;
mod computer;
mod server;
mod egress_proxy;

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
