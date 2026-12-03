//! Single-tenant gateway for the SPACE Native execution API.

mod api;
mod artifacts;
mod audit;
mod auth;
mod config;
mod error;
mod mcp;
mod policy;
mod replay;
mod state;
mod store;
mod tools;
mod transport;
mod workspace;

pub use api::http_router;
pub use artifacts::{Artifact, ArtifactError, ArtifactStore};
pub use auth::HttpAuth;
pub use config::{ConfigError, GatewayConfig, GuestTransportMode, ServerConfig};
pub use error::GatewayError;
pub use mcp::serve_stdio;
pub use policy::{GatewayPolicy, Quotas};
pub use replay::ReplayOptions;
pub use state::{CancelResult, Gateway};
pub use workspace::{SandboxRole, Workspace, WorkspaceAction, WorkspaceSandbox};

pub const RUN_CODE_SCHEMA: &str = include_str!("../../../schemas/run_code.schema.json");
pub const RUN_COMPUTER_SCHEMA: &str = include_str!("../../../schemas/run_computer.schema.json");
pub const RUN_BROWSER_SCHEMA: &str = include_str!("../../../schemas/run_browser.schema.json");
pub const TOOL_RESULT_SCHEMA: &str = include_str!("../../../schemas/tool_result.schema.json");
