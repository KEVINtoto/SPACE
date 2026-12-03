use std::{
    env,
    error::Error,
    io,
    net::{SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent_browserd::{
    cdp::{CdpBrowser, CdpConfig},
    egress_proxy::EgressProxy,
    server,
};
use agent_sandbox_protocol::guest::{BROWSER_DOWNLOADS_DIR, GUEST_TOKEN_FILE};
use tokio::{net::TcpListener, time::interval};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use url::Url;

const USAGE: &str = "Usage: agent-browserd [--bind ADDRESS] [--proxy-bind ADDRESS] \
[--cdp-url http://127.0.0.1:9222] [--chromium-uid UID] [--token-file PATH] \
[--download-dir PATH] [--require-init-stamp PATH]";

struct Config {
    bind: SocketAddr,
    proxy_bind: SocketAddr,
    cdp_url: Url,
    chromium_uid: Option<u32>,
    token_file: PathBuf,
    init_stamp: PathBuf,
    download_dir: PathBuf,
}

impl Config {
    fn from_args() -> Result<Option<Self>, Box<dyn Error + Send + Sync>> {
        let mut config = Self {
            bind: "0.0.0.0:891".parse()?,
            proxy_bind: "127.0.0.1:893".parse()?,
            cdp_url: Url::parse("http://127.0.0.1:9222")?,
            chromium_uid: None,
            token_file: GUEST_TOKEN_FILE.into(),
            init_stamp: "/run/agent-init/ready".into(),
            download_dir: BROWSER_DOWNLOADS_DIR.into(),
        };
        let mut args = env::args().skip(1);
        while let Some(option) = args.next() {
            if matches!(option.as_str(), "--help" | "-h") {
                return Ok(None);
            }
            let value = args
                .next()
                .ok_or("a browserd option is missing its value")?;
            match option.as_str() {
                "--bind" => config.bind = value.parse()?,
                "--proxy-bind" => config.proxy_bind = value.parse()?,
                "--cdp-url" => config.cdp_url = Url::parse(&value)?,
                "--chromium-uid" => config.chromium_uid = Some(value.parse()?),
                "--token-file" => config.token_file = value.into(),
                "--require-init-stamp" => config.init_stamp = value.into(),
                "--download-dir" => config.download_dir = value.into(),
                _ => return Err("unknown browserd option; use --help".into()),
            }
        }
        Ok(Some(config))
    }

    fn endpoint(&self) -> Option<SocketAddrV4> {
        let url = &self.cdp_url;
        if url.scheme() != "http"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let url::Host::Ipv4(ip) = url.host()? else {
            return None;
        };
        (ip == std::net::Ipv4Addr::LOCALHOST)
            .then_some(ip)
            .zip(url.port())
            .map(|(ip, port)| SocketAddrV4::new(ip, port))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let Some(config) = Config::from_args()? else {
        println!("{USAGE}");
        return Ok(());
    };
    tracing_subscriber::fmt().with_writer(io::stderr).init();
    if !cfg!(target_os = "linux") {
        return Err("browserd requires Linux to verify Chromium listener ownership".into());
    }
    if !config.proxy_bind.ip().is_loopback() {
        return Err("egress proxy must bind loopback".into());
    }
    verify_stamp(&config.init_stamp).await?;
    let endpoint = config
        .endpoint()
        .ok_or("CDP URL must use a literal 127.0.0.1 with an explicit port")?;
    let chromium_uid = match config.chromium_uid {
        Some(uid) => uid,
        None => chromium_uid().await?,
    };
    if chromium_uid == 0 {
        return Err("Chromium listener owner must be a non-root UID".into());
    }
    let private_runtime = config
        .token_file
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .ok_or("token file must be inside the private guest runtime directory")?;
    let browser = CdpBrowser::new(CdpConfig {
        endpoint,
        chromium_uid,
        download_dir: config.download_dir,
        origins_dir: private_runtime.join("browser-origins"),
    })
    .map_err(|_| "could not create browserd CDP configuration")?;
    let test_origins = env::var("AGENT_TEST_ALLOW_LOOPBACK_ORIGINS").unwrap_or_default();
    let egress = EgressProxy::new(&test_origins)?;
    let control_listener = TcpListener::bind(config.bind).await?;
    let proxy_listener = TcpListener::bind(config.proxy_bind).await?;
    let shutdown = CancellationToken::new();
    let tasks = TaskTracker::new();
    let router = server::router(
        Arc::new(browser),
        egress.clone(),
        config.token_file,
        shutdown.clone(),
        tasks.clone(),
    );
    tasks.spawn(on_signal(shutdown.clone()));
    tasks.spawn(prune_spool(shutdown.child_token()));
    tracing::info!(control = %config.bind, proxy = %config.proxy_bind, "browserd listening");

    let (control, proxy) = tokio::join!(
        async {
            let result = axum::serve(control_listener, router)
                .with_graceful_shutdown(shutdown.clone().cancelled_owned())
                .await;
            shutdown.cancel();
            result
        },
        async {
            let result = egress.serve(proxy_listener, shutdown.child_token()).await;
            shutdown.cancel();
            result
        },
    );
    tasks.close();
    tasks.wait().await;
    control?;
    proxy?;
    Ok(())
}

#[cfg(unix)]
async fn on_signal(shutdown: CancellationToken) {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        },
        Err(error) => {
            tracing::error!(%error, "could not register SIGTERM handler");
        }
    }
    shutdown.cancel();
}

#[cfg(not(unix))]
async fn on_signal(shutdown: CancellationToken) {
    tokio::select! {
        _ = shutdown.cancelled() => {},
        _ = tokio::signal::ctrl_c() => shutdown.cancel(),
    }
}

async fn verify_stamp(path: &Path) -> io::Result<()> {
    if tokio::fs::symlink_metadata(path).await?.is_file() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guest initialization stamp is not a regular file",
        ))
    }
}

async fn chromium_uid() -> Result<u32, Box<dyn Error + Send + Sync>> {
    let passwd = tokio::fs::read_to_string("/etc/passwd").await?;
    for line in passwd.lines() {
        let mut fields = line.split(':');
        if fields.next() == Some("agentbrowser") {
            return Ok(fields
                .nth(1)
                .ok_or("agentbrowser has no configured UID")?
                .parse()?);
        }
    }
    Err("agentbrowser account is missing; configure the guest before starting browserd".into())
}

async fn prune_spool(shutdown: CancellationToken) {
    let mut ticks = interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = ticks.tick() => {
                if !matches!(tokio::task::spawn_blocking(agent_guest_ctl::spool::prune_stale_spool).await, Ok(Ok(()))) {
                    tracing::warn!("could not prune stale command bridge files");
                }
            },
        }
    }
}
