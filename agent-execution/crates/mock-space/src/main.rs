use std::{env, error::Error, net::SocketAddr};

use agent_mock_space::{MockConfig, MockSpace, router};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let address: SocketAddr = env::var("MOCK_SPACE_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_owned())
        .parse()?;
    if !address.ip().is_loopback() {
        return Err("Mock SPACE listens on loopback only".into());
    }
    let mut config = MockConfig::new(env::var("MOCK_SPACE_API_TOKEN")?);
    config.port_sessions_enabled =
        env::var("MOCK_SPACE_DISABLE_PORT_SESSIONS").as_deref() != Ok("1");
    let mock = MockSpace::local(config)?;
    let listener = TcpListener::bind(address).await?;
    axum::serve(listener, router(mock.clone()))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            mock.shutdown();
        })
        .await?;
    Ok(())
}
