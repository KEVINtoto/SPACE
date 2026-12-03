use std::{env, error::Error, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use agent_computerd::{server, x11::X11Backend};
use agent_sandbox_protocol::guest::GUEST_TOKEN_FILE;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

struct Config {
    bind: SocketAddr,
    display: String,
    authority: PathBuf,
    token_file: PathBuf,
    init_stamp: PathBuf,
}

impl Config {
    fn read() -> Result<Option<Self>, Box<dyn Error>> {
        let mut config = Self {
            bind: "0.0.0.0:892".parse()?,
            display: env::var("DISPLAY").unwrap_or_else(|_| ":99".into()),
            authority: env::var_os("XAUTHORITY")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/run/agentbrowser/Xauthority".into()),
            token_file: GUEST_TOKEN_FILE.into(),
            init_stamp: "/run/agent-init/ready".into(),
        };
        let mut args = env::args().skip(1);
        while let Some(option) = args.next() {
            if matches!(option.as_str(), "--help" | "-h") {
                return Ok(None);
            }
            let value = args
                .next()
                .ok_or("a computerd option is missing its value")?;
            match option.as_str() {
                "--bind" => config.bind = value.parse()?,
                "--display" => config.display = value,
                "--xauthority" => config.authority = value.into(),
                "--token-file" => config.token_file = value.into(),
                "--require-init-stamp" => config.init_stamp = value.into(),
                _ => return Err("unknown computerd option; use --help".into()),
            }
        }
        Ok(Some(config))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let Some(config) = Config::read()? else {
        println!(
            "Usage: agent-computerd [--bind ADDRESS] [--display :99] [--xauthority PATH] [--token-file PATH] [--require-init-stamp PATH]"
        );
        return Ok(());
    };
    if !cfg!(target_os = "linux") {
        return Err("computerd requires Linux to verify X11 listener ownership".into());
    }
    if !tokio::fs::symlink_metadata(&config.init_stamp)
        .await?
        .is_file()
    {
        return Err("guest initialization stamp is not a regular file".into());
    }
    let listener = TcpListener::bind(config.bind).await?;
    let mut epoch = [0; 8];
    getrandom::fill(&mut epoch).map_err(|_| "could not generate frame epoch")?;
    let shutdown = CancellationToken::new();
    let tasks = TaskTracker::new();
    let backend = Arc::new(X11Backend::spawn(
        config.display,
        config.authority,
        u64::from_ne_bytes(epoch),
        shutdown.clone(),
    )?);
    let mut term = signal(SignalKind::terminate())?;
    let router = server::router(
        backend.clone(),
        Uuid::now_v7(),
        config.token_file,
        shutdown.clone(),
        tasks.clone(),
    );
    let serve =
        axum::serve(listener, router).with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let graceful = async {
        tokio::select! {
            _ = shutdown.cancelled() => false,
            _ = term.recv() => true,
            _ = tokio::signal::ctrl_c() => true,
        }
    };
    let (result, signal_received) = tokio::join!(
        async {
            let result = serve.await;
            shutdown.cancel();
            result
        },
        async {
            let received = graceful.await;
            shutdown.cancel();
            received
        }
    );
    tasks.close();
    tasks.wait().await;
    tokio::time::timeout(Duration::from_secs(5), backend.wait_stopped()).await?;
    result?;
    if !signal_received {
        return Err("X11 worker stopped".into());
    }
    Ok(())
}
