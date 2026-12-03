use std::process::ExitCode;

#[cfg(unix)]
mod bridge;

#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    use std::io::Write as _;

    match bridge::run(std::env::args_os().skip(1)).await {
        Ok(output) => {
            let mut stdout = std::io::stdout().lock();
            if let Err(error) = stdout.write_all(&output).and_then(|()| stdout.flush()) {
                eprintln!("agent-guest-ctl: could not write the bridge reply: {error}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("agent-guest-ctl: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!("agent-guest-ctl requires a Unix guest");
    ExitCode::FAILURE
}
