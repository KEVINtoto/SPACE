use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use pplx_space_spaced_guest_agent::AgentUiRunConfig;

#[derive(Parser)]
#[command(
    name = "space-agent",
    about = "SPACE guest desktop agent",
    version,
    disable_version_flag = true
)]
struct Cli {
    /// Print version.
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version)]
    _version: (),

    /// Guest initialization stamp written by the template init script.
    #[arg(long = "require-init-stamp", default_value = "/run/agent-init/ready")]
    require_init_stamp: PathBuf,

    /// Local X11 display used by the computer engine.
    #[arg(long, env = "DISPLAY", default_value = ":99")]
    display: String,

    /// Xauthority file shared with the desktop session.
    #[arg(
        long,
        env = "XAUTHORITY",
        default_value = "/run/agentbrowser/Xauthority"
    )]
    xauthority: PathBuf,

    /// Chromium CDP discovery URL. Must be IPv4 loopback.
    #[arg(long = "cdp-url", default_value = "http://127.0.0.1:9222")]
    cdp_url: String,

    /// Expected Chromium listener UID. Default reads the agentbrowser account.
    #[arg(long = "chromium-uid")]
    chromium_uid: Option<u32>,

    /// Directory for browser downloads.
    #[arg(
        long = "download-dir",
        default_value = "/var/lib/agentbrowser/downloads"
    )]
    download_dir: PathBuf,
}

impl TryFrom<Cli> for AgentUiRunConfig {
    type Error = anyhow::Error;

    fn try_from(cli: Cli) -> Result<Self, Self::Error> {
        let mut config = AgentUiRunConfig::production();
        config.init_stamp = cli.require_init_stamp;
        config.display = cli.display;
        config.xauthority = cli.xauthority;
        config.chromium_uid = cli.chromium_uid;
        config.download_dir = cli.download_dir;
        config.cdp_endpoint = pplx_space_spaced_guest_agent::parse_cdp_endpoint(&cli.cdp_url)
            .context("invalid --cdp-url")?;
        Ok(config)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = AgentUiRunConfig::try_from(Cli::parse())?;
    let telemetry = pplx_space_service_host::init_service("space-agent")?;
    let shutdown = pplx_space_service_lifecycle::shutdown::shutdown_token();
    let result = pplx_space_spaced_guest_agent::run(config, shutdown).await;
    pplx_space_service_host::shutdown_telemetry(telemetry).await;
    Ok(result?)
}
