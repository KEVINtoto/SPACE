use std::error::Error;

use agent_space_client::{SpaceClient, SpaceConfig};
use agent_tool_gateway::{Gateway, GatewayConfig, ServerConfig, http_router, serve_stdio};
use tokio::net::TcpListener;
use tracing::Level;
use tracing_subscriber::{filter::Targets, prelude::*};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let stdio = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--mcp-stdio" => true,
        _ => return Err("usage: agent-tool-gateway [--mcp-stdio]".into()),
    };
    // Keep dependency diagnostics off the audit channel. Transport diagnostics
    // can include complete tool arguments or JSON-RPC cancellation reasons.
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::stderr),
        )
        .with(Targets::new().with_target("agent_tool_gateway", Level::INFO))
        .init();
    let config = GatewayConfig::from_env()?;
    let client = SpaceClient::new(SpaceConfig::from_env()?)?;
    if stdio {
        let gateway = Gateway::open(config, client).await?;
        let result = serve_stdio(gateway.clone()).await;
        gateway.shutdown().await;
        return result;
    }

    let server = ServerConfig::from_env()?;
    let listener = TcpListener::bind(server.listen).await?;
    let gateway = Gateway::open(config, client).await?;
    let app = http_router(gateway.clone(), server.auth);
    let draining = gateway.clone();
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            draining.shutdown().await;
        })
        .await;
    gateway.shutdown().await;
    result?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
