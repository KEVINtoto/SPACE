//! SPACE Native v1 client with separate control- and data-plane credentials.

pub mod config;
pub mod error;
mod http;
pub mod models;
pub mod network_policy;
pub mod sse;

pub use config::SpaceConfig;
pub use error::Error;
pub use http::{PORT_RENEWAL_MARGIN, SpaceClient};
