//! Loopback SPACE simulator for trusted development and API contract tests.

pub mod executor;
mod routes;
mod state;

pub use routes::{control_plane, data_plane, router};
pub use state::{MockConfig, MockSetupError, MockSpace};
