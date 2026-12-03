use std::{env, error::Error, path::PathBuf, process::ExitCode, time::Duration};

use clap::{Parser, Subcommand};
use uuid::Uuid;

#[path = "publish_template/admin.rs"]
mod admin;
#[path = "publish_template/archive.rs"]
mod archive;
#[path = "publish_template/recipe.rs"]
mod recipe;

const TEMPLATE: &str = "agent-sandbox";
const RECIPE: &str = "templates/firecracker/recipes/agent-sandbox.toml";
const GUEST_FILES: &str = "agent-execution/docker/agent-sandbox-dev/guest";
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(about = "Pack and submit an agent-sandbox template build")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pack desktop binaries and guest setup files. Print the TAR's SHA-256.
    Pack {
        #[arg(long)]
        bin_dir: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Defaults to agent-execution/docker/agent-sandbox-dev/guest in the checkout.
        #[arg(long)]
        guest_dir: Option<PathBuf>,
    },
    /// Submit through the Admin API, wait for completion and print the immutable reference.
    Submit {
        /// Immutable parent reference, agent-browser@sha256:<hex> or agent-browser@blake3:<hex>.
        #[arg(long)]
        base: String,
        /// SHA-256 returned by the authorized build-manager blob upload.
        #[arg(long)]
        blob_sha256: String,
        /// Defaults to templates/firecracker/recipes/agent-sandbox.toml in the checkout.
        #[arg(long)]
        recipe: Option<PathBuf>,
        /// Promote an explicitly requested release tag. May be supplied more than once.
        #[arg(long)]
        publish_tag: Vec<String>,
        /// Print the request JSON without contacting a server.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value_t = 7200, value_parser = clap::value_parser!(u64).range(1..=86400))]
        poll_timeout_secs: u64,
    },
    /// Inspect an existing build using SPACE_API_URL and SPACE_API_TOKEN.
    Status {
        #[arg(long)]
        job_id: Uuid,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse().command).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("publish_template: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Pack {
            bin_dir,
            output,
            guest_dir,
        } => {
            let guest_dir = checkout_path(guest_dir, GUEST_FILES)?;
            println!("{}", archive::pack(&bin_dir, &guest_dir, &output)?);
        }
        Command::Submit {
            base,
            blob_sha256,
            recipe: path,
            publish_tag,
            dry_run,
            poll_timeout_secs,
        } => {
            let path = checkout_path(path, RECIPE)?;
            let body = recipe::request(&path, &base, &blob_sha256, publish_tag)?;
            if dry_run {
                println!("{body}");
            } else {
                let client = admin::Client::from_env()?;
                let job_id = client.submit(body).await?;
                eprintln!(
                    "Build {job_id} submitted. Inspect with publish_template status --job-id {job_id}"
                );
                let status = client
                    .wait(job_id, Duration::from_secs(poll_timeout_secs))
                    .await?;
                println!("{}", status.reference()?);
            }
        }
        Command::Status { job_id } => {
            let status = admin::Client::from_env()?.status(job_id).await?;
            println!("{}", serde_json::to_string(&status)?);
        }
    }
    Ok(())
}

fn checkout_path(explicit: Option<PathBuf>, relative: &'static str) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    env::current_dir()?
        .ancestors()
        .map(|ancestor| ancestor.join(relative))
        .find(|candidate| candidate.exists())
        .ok_or_else(|| format!("could not find {relative} in the current checkout").into())
}

#[cfg(test)]
#[path = "publish_template/tests.rs"]
mod tests;
