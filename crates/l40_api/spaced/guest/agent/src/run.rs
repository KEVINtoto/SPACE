use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::{
    browser::{BrowserBackend, CdpBrowser, CdpConfig},
    computer::X11Backend,
    egress_proxy::{CHROMIUM_PROXY_ADDR, EgressProxy, ProxyConfigError},
    server::{AgentUiService, serve_unix},
};

#[cfg(test)]
use crate::computer::RawFrame;

pub const PRODUCTION_SOCKET_PATH: &str = "/run/agentui/agent-ui.sock";
pub const PRODUCTION_RUNTIME_DIR: &str = "/run/agentui";
pub const PRODUCTION_INIT_STAMP: &str = "/run/agent-init/ready";
pub const PRODUCTION_ALLOWED_UID: u32 = 0;

const SOCKET_MODE: u32 = 0o600;
const RUNTIME_DIR_MODE: u32 = 0o700;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum AgentUiRunError {
    #[error("space-agent requires Linux")]
    UnsupportedPlatform,
    #[error("space-agent must run as the agentui account")]
    WrongServiceUser,
    #[error("guest initialization stamp is not a regular file")]
    InitStamp,
    #[error("runtime directory is missing or not a private directory owned by this process")]
    RuntimeDirectory,
    #[error("refusing to replace a live UI socket")]
    SocketBusy,
    #[error("UI socket path exists and is not a socket owned by this process")]
    SocketPath,
    #[error("CDP URL must use a literal 127.0.0.1 with an explicit port")]
    InvalidCdpUrl,
    #[error("Chromium listener owner must be a non-root UID")]
    ChromiumUid,
    #[error("egress proxy must bind a loopback address")]
    ProxyNotLoopback,
    #[error("computer engine failed to start")]
    Computer(#[source] std::io::Error),
    #[error("browser engine failed to start: {0}")]
    Browser(String),
    #[error("guest account {name} is missing")]
    MissingAccount { name: &'static str },
    #[error(transparent)]
    ProxyConfig(#[from] ProxyConfigError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Transport(#[from] tonic::transport::Error),
}

#[derive(Clone, Debug)]
pub struct AgentUiRunConfig {
    pub socket_path: PathBuf,
    pub runtime_dir: PathBuf,
    pub init_stamp: PathBuf,
    pub allowed_uid: u32,
    pub display: String,
    pub xauthority: PathBuf,
    pub cdp_endpoint: SocketAddrV4,
    pub chromium_uid: Option<u32>,
    pub download_dir: PathBuf,
    pub origins_dir: PathBuf,
    pub proxy_bind: SocketAddr,
    pub require_agentui_user: bool,
}

impl AgentUiRunConfig {
    pub fn production() -> Self {
        Self {
            socket_path: PRODUCTION_SOCKET_PATH.into(),
            runtime_dir: PRODUCTION_RUNTIME_DIR.into(),
            init_stamp: PRODUCTION_INIT_STAMP.into(),
            allowed_uid: PRODUCTION_ALLOWED_UID,
            display: ":99".into(),
            xauthority: "/run/agentbrowser/Xauthority".into(),
            cdp_endpoint: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9222),
            chromium_uid: None,
            download_dir: "/var/lib/agentbrowser/downloads".into(),
            origins_dir: "/run/agentui/browser-origins".into(),
            proxy_bind: CHROMIUM_PROXY_ADDR
                .parse()
                .expect("CHROMIUM_PROXY_ADDR is a valid socket address"),
            require_agentui_user: true,
        }
    }
}

pub fn parse_cdp_endpoint(url: &str) -> Result<SocketAddrV4, AgentUiRunError> {
    let url = url::Url::parse(url).map_err(|_| AgentUiRunError::InvalidCdpUrl)?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AgentUiRunError::InvalidCdpUrl);
    }
    match (url.host(), url.port()) {
        (Some(url::Host::Ipv4(ip)), Some(port)) if ip == Ipv4Addr::LOCALHOST && port != 0 => {
            Ok(SocketAddrV4::new(ip, port))
        }
        _ => Err(AgentUiRunError::InvalidCdpUrl),
    }
}

pub async fn run(
    config: AgentUiRunConfig,
    shutdown: CancellationToken,
) -> Result<(), AgentUiRunError> {
    if !cfg!(target_os = "linux") {
        return Err(AgentUiRunError::UnsupportedPlatform);
    }
    prepare_runtime(&config).await?;
    let computer_shutdown = shutdown.clone();
    let egress = EgressProxy::new("")?;
    let computer = Arc::new(
        X11Backend::spawn_with_egress(
            config.display.clone(),
            config.xauthority.clone(),
            frame_epoch(),
            computer_shutdown,
            egress.clone(),
        )
        .map_err(AgentUiRunError::Computer)?,
    );
    let chromium_uid = match config.chromium_uid {
        Some(uid) => uid,
        None => lookup_passwd_uid("agentbrowser").await?,
    };
    if chromium_uid == 0 {
        return Err(AgentUiRunError::ChromiumUid);
    }
    ensure_private_dir(&config.origins_dir).await?;
    let browser = Arc::new(
        CdpBrowser::new_with_egress(
            CdpConfig {
                endpoint: config.cdp_endpoint,
                chromium_uid,
                download_dir: config.download_dir.clone(),
                origins_dir: config.origins_dir.clone(),
            },
            egress.clone(),
        )
        .map_err(|error| AgentUiRunError::Browser(error.message))?,
    );
    // Chromium may still be coming up. A failed probe does not block the
    // private socket; later browser calls retry discovery.
    if let Err(error) = browser.health().await {
        tracing::warn!(error = %error.message, "browser health probe failed at startup");
    }
    let service = AgentUiService::with_desktop(
        computer.clone(),
        browser,
        egress.clone(),
        config.allowed_uid,
    );
    if !service.has_default_browser_context() {
        return Err(AgentUiRunError::Browser(
            "default browser context was not constructed".into(),
        ));
    }
    serve_prepared(config, service, egress, Some(computer), shutdown).await
}

#[cfg(test)]
pub(crate) async fn run_synthetic(
    config: AgentUiRunConfig,
    frame: RawFrame,
    shutdown: CancellationToken,
) -> Result<(), AgentUiRunError> {
    prepare_runtime(&config).await?;
    let egress = EgressProxy::new("")?;
    let service = AgentUiService::with_static_frame(frame, config.allowed_uid);
    serve_prepared(config, service, egress, None, shutdown).await
}

async fn serve_prepared(
    config: AgentUiRunConfig,
    service: AgentUiService,
    egress: EgressProxy,
    computer: Option<Arc<X11Backend>>,
    shutdown: CancellationToken,
) -> Result<(), AgentUiRunError> {
    let listener = UnixListener::bind(&config.socket_path)?;
    set_socket_mode(&config.socket_path)?;
    let proxy_listener = bind_loopback_proxy(config.proxy_bind).await?;
    tracing::info!(
        socket = %config.socket_path.display(),
        proxy = %proxy_listener.local_addr()?,
        "space-agent listening"
    );

    let proxy_shutdown = shutdown.child_token();
    let proxy = tokio::spawn({
        let egress = egress.clone();
        async move { egress.serve(proxy_listener, proxy_shutdown).await }
    });
    let uds = serve_unix(listener, service.clone(), shutdown.clone()).await;
    shutdown.cancel();
    let proxy_result = proxy.await.map_err(|error| {
        AgentUiRunError::Io(std::io::Error::other(format!(
            "egress proxy task failed: {error}"
        )))
    })?;
    if let Some(computer) = computer {
        let _ = tokio::time::timeout(STOP_TIMEOUT, computer.wait_stopped()).await;
    }
    if let Err(error) = service.release_held_keys().await {
        tracing::warn!(error = %error.message, "could not release browser keys during shutdown");
    }
    remove_owned_socket(&config.socket_path).await;
    uds?;
    proxy_result?;
    Ok(())
}

async fn prepare_runtime(config: &AgentUiRunConfig) -> Result<(), AgentUiRunError> {
    if config.require_agentui_user {
        require_agentui_user().await?;
    }
    require_init_stamp(&config.init_stamp).await?;
    require_runtime_dir(&config.runtime_dir).await?;
    reclaim_stale_socket(&config.socket_path).await
}

async fn require_agentui_user() -> Result<(), AgentUiRunError> {
    let current = nix::unistd::Uid::effective();
    if current.is_root() {
        return Err(AgentUiRunError::WrongServiceUser);
    }
    let agentui = lookup_passwd_uid("agentui").await?;
    if current.as_raw() != agentui {
        return Err(AgentUiRunError::WrongServiceUser);
    }
    Ok(())
}

async fn lookup_passwd_uid(name: &'static str) -> Result<u32, AgentUiRunError> {
    let passwd = tokio::fs::read_to_string("/etc/passwd").await?;
    for line in passwd.lines() {
        let mut fields = line.split(':');
        if fields.next() == Some(name) {
            let uid = fields
                .nth(1)
                .ok_or(AgentUiRunError::MissingAccount { name })?
                .parse()
                .map_err(|_| AgentUiRunError::MissingAccount { name })?;
            return Ok(uid);
        }
    }
    Err(AgentUiRunError::MissingAccount { name })
}

async fn require_init_stamp(path: &Path) -> Result<(), AgentUiRunError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| AgentUiRunError::InitStamp)?;
    if metadata.file_type().is_file() {
        Ok(())
    } else {
        Err(AgentUiRunError::InitStamp)
    }
}

async fn require_runtime_dir(path: &Path) -> Result<(), AgentUiRunError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| AgentUiRunError::RuntimeDirectory)?;
    let mode = metadata.permissions().mode() & 0o777;
    if metadata.file_type().is_dir()
        && metadata.uid() == nix::unistd::Uid::effective().as_raw()
        && mode == RUNTIME_DIR_MODE
    {
        Ok(())
    } else {
        Err(AgentUiRunError::RuntimeDirectory)
    }
}

async fn ensure_private_dir(path: &Path) -> Result<(), AgentUiRunError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && metadata.uid() == nix::unistd::Uid::effective().as_raw() =>
        {
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(RUNTIME_DIR_MODE))
                .await?;
            Ok(())
        }
        Ok(_) => Err(AgentUiRunError::RuntimeDirectory),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::create_dir(path).await?;
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(RUNTIME_DIR_MODE))
                .await?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

async fn reclaim_stale_socket(path: &Path) -> Result<(), AgentUiRunError> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_socket() || metadata.uid() != nix::unistd::Uid::effective().as_raw()
    {
        return Err(AgentUiRunError::SocketPath);
    }
    match UnixStream::connect(path).await {
        Ok(_) => Err(AgentUiRunError::SocketBusy),
        Err(_) => {
            tokio::fs::remove_file(path).await?;
            Ok(())
        }
    }
}

fn set_socket_mode(path: &Path) -> Result<(), AgentUiRunError> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    Ok(())
}

async fn bind_loopback_proxy(address: SocketAddr) -> Result<TcpListener, AgentUiRunError> {
    if !address.ip().is_loopback() {
        return Err(AgentUiRunError::ProxyNotLoopback);
    }
    let listener = TcpListener::bind(address).await?;
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(AgentUiRunError::ProxyNotLoopback);
    }
    Ok(listener)
}

async fn remove_owned_socket(path: &Path) {
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await
        && metadata.file_type().is_socket()
        && metadata.uid() == nix::unistd::Uid::effective().as_raw()
        && let Err(error) = tokio::fs::remove_file(path).await
    {
        tracing::warn!(error = %error, path = %path.display(), "could not remove UI socket");
    }
}

fn frame_epoch() -> u64 {
    uuid::Uuid::now_v7().as_u64_pair().0
}

#[cfg(test)]
mod tests;
