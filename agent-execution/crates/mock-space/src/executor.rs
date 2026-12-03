use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};

use agent_space_client::models::{CreateCommandRequest, ProcessExitStatus};
use rustix::process::{Pid, Signal, kill_process_group};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

mod docker;
pub(crate) mod files;

pub use docker::{DockerSandboxBackend, DockerTarget};

/// Runs trusted fixtures as the current OS user in a disposable directory.
#[derive(Default, Debug)]
pub struct LocalProcessBackend;

pub enum Backend {
    Local(LocalProcessBackend),
    Docker(DockerSandboxBackend),
}

impl From<LocalProcessBackend> for Backend {
    fn from(backend: LocalProcessBackend) -> Self {
        Self::Local(backend)
    }
}

impl From<DockerSandboxBackend> for Backend {
    fn from(backend: DockerSandboxBackend) -> Self {
        Self::Docker(backend)
    }
}

impl Backend {
    pub(crate) fn allocate(&mut self) -> Result<ExecutionSandbox, ExecutionError> {
        match self {
            Self::Local(_) => {
                let dir = tempfile::tempdir()?;
                std::fs::create_dir_all(dir.path().join("home/user/workspace"))?;
                Ok(ExecutionSandbox::Local(Arc::new(dir)))
            }
            Self::Docker(backend) => backend
                .targets
                .pop_front()
                .map(ExecutionSandbox::Docker)
                .ok_or(ExecutionError::NoContainer),
        }
    }
}

#[derive(Clone)]
pub(crate) enum ExecutionSandbox {
    Local(Arc<TempDir>),
    Docker(DockerTarget),
}

impl ExecutionSandbox {
    pub(crate) fn port(&self, port: u16) -> Option<SocketAddr> {
        match self {
            Self::Local(_) => None,
            Self::Docker(target) => target.ports.get(&port).copied(),
        }
    }

    pub(crate) async fn spawn(
        &self,
        request: &CreateCommandRequest,
    ) -> Result<RunningCommand, ExecutionError> {
        let (mut child, control) = match self {
            Self::Local(dir) => {
                let home = guest_home(request.user.as_deref())?;
                let cwd = guest_path(
                    request.cwd.as_deref().unwrap_or(&home),
                    request.user.as_deref(),
                )?;
                let cwd = files::local_path(dir.path(), &cwd, false)?;
                let mut command = Command::new(&request.command[0]);
                command
                    .args(request.command[1..].iter().map(|argument| {
                        if ["/home/", "/run/"]
                            .iter()
                            .any(|base| argument.starts_with(base))
                            && let Ok(guest) = guest_path(argument, request.user.as_deref())
                        {
                            return dir
                                .path()
                                .join(guest.trim_start_matches('/'))
                                .into_os_string();
                        }
                        argument.into()
                    }))
                    .current_dir(cwd)
                    .env_clear()
                    .env("PATH", "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin")
                    .env("HOME", dir.path().join(home.trim_start_matches('/')))
                    .env("TMPDIR", dir.path())
                    .envs(&request.env);
                let child = pipe_command(&mut command).spawn()?;
                let pid = child.id().ok_or(ExecutionError::NotRunning)?;
                (child, ProcessControl::Local(pid))
            }
            Self::Docker(target) => {
                guest_home(request.user.as_deref())?;
                let mut command = target.command(request.user.as_deref(), false);
                if let Some(cwd) = &request.cwd {
                    command
                        .arg("--workdir")
                        .arg(guest_path(cwd, request.user.as_deref())?);
                } else {
                    command
                        .arg("--workdir")
                        .arg(guest_home(request.user.as_deref())?);
                }
                for (key, value) in &request.env {
                    command.arg("--env").arg(format!("{key}={value}"));
                }
                // Start setsid as a non-leader. The shell's wait preserves
                // 128+signal, which setsid --wait reduces to the signal number
                // when it forks out of a Docker-created process group.
                const RUN_GUEST: &str = r#"
                    /usr/bin/setsid /bin/sh -c 'printf "%s\n" "$$"; exec "$@"' mock-space "$@" &
                    wait "$!" 2>/dev/null
                "#;
                command
                    .arg(&target.container)
                    .args(["/bin/sh", "-c", RUN_GUEST, "mock-space"])
                    .args(&request.command);
                let child = pipe_command(&mut command).spawn()?;
                (
                    child,
                    ProcessControl::Docker(target.clone(), request.user.clone(), 0),
                )
            }
        };
        let mut stdout = BufReader::new(child.stdout.take().ok_or(ExecutionError::NotRunning)?);
        let stderr = child.stderr.take().ok_or(ExecutionError::NotRunning)?;
        let control = match control {
            ProcessControl::Docker(target, user, _) => {
                let mut line = String::new();
                timeout(Duration::from_secs(5), stdout.read_line(&mut line))
                    .await
                    .map_err(|_| ExecutionError::StartTimeout)??;
                let pid = line
                    .trim()
                    .parse()
                    .ok()
                    .filter(|&pid| pid > 1)
                    .ok_or(ExecutionError::NotRunning)?;
                ProcessControl::Docker(target, user, pid)
            }
            local => local,
        };
        Ok(RunningCommand {
            child,
            stdout,
            stderr,
            control,
        })
    }
}

fn pipe_command(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("no registered Docker sandbox remains")]
    NoContainer,
    #[error("invalid guest path or user")]
    GuestPath,
    #[error("invalid Docker target or registered backend port")]
    DockerTarget,
    #[error("process is not running")]
    NotRunning,
    #[error("Docker process start timed out")]
    StartTimeout,
    #[error("unsupported signal")]
    Signal,
    #[error("guest file operation failed")]
    FileOperation,
}

pub(crate) fn guest_home(user: Option<&str>) -> Result<String, ExecutionError> {
    let user = user.unwrap_or("user");
    if user.is_empty()
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(ExecutionError::GuestPath);
    }
    Ok(if user == "root" {
        "/root".to_owned()
    } else {
        format!("/home/{user}")
    })
}

pub(crate) fn guest_path(raw: &str, user: Option<&str>) -> Result<String, ExecutionError> {
    if raw.is_empty()
        || raw.len() > 4096
        || raw.chars().any(char::is_control)
        || raw.starts_with("//")
        || raw.starts_with("\\\\")
        || raw.as_bytes().get(1) == Some(&b':')
    {
        return Err(ExecutionError::GuestPath);
    }
    let path = if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("{}/{raw}", guest_home(user)?)
    };
    let mut pieces = Vec::new();
    for piece in path.split('/') {
        match piece {
            "." | "" => {}
            ".." => {
                pieces.pop().ok_or(ExecutionError::GuestPath)?;
            }
            name => pieces.push(name),
        }
    }
    Ok(format!("/{}", pieces.join("/")))
}

enum ProcessControl {
    Local(u32),
    Docker(DockerTarget, Option<String>, u32),
}

impl ProcessControl {
    fn pid(&self) -> u32 {
        match self {
            Self::Local(pid) | Self::Docker(_, _, pid) => *pid,
        }
    }

    async fn signal(&self, signal: i32) -> Result<(), ExecutionError> {
        match self {
            Self::Local(pid) => {
                let pid = Pid::from_raw(*pid as i32).ok_or(ExecutionError::NotRunning)?;
                let signal = Signal::from_named_raw(signal).ok_or(ExecutionError::Signal)?;
                kill_process_group(pid, signal).map_err(io::Error::from)?;
            }
            Self::Docker(target, user, pid) => {
                let status = timeout(
                    Duration::from_secs(5),
                    target
                        .exec(user.as_deref(), false)
                        .args([
                            "/bin/kill",
                            "-s",
                            &signal.to_string(),
                            "--",
                            &format!("-{pid}"),
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .status(),
                )
                .await
                .map_err(|_| ExecutionError::NotRunning)??;
                if !status.success() {
                    return Err(ExecutionError::NotRunning);
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct SignalRequest {
    pub signal: i32,
    pub result: oneshot::Sender<Result<(), ExecutionError>>,
}

pub(crate) struct RunningCommand {
    child: Child,
    stdout: BufReader<ChildStdout>,
    stderr: ChildStderr,
    control: ProcessControl,
}

pub(crate) struct Exit {
    pub code: i32,
    pub status: ProcessExitStatus,
    pub signal: Option<i32>,
    pub output_truncated: bool,
}

impl RunningCommand {
    pub(crate) fn pid(&self) -> u32 {
        self.control.pid()
    }

    pub(crate) async fn run(
        mut self,
        command_timeout: Duration,
        cancel: CancellationToken,
        mut signals: mpsc::Receiver<SignalRequest>,
        mut emit: impl FnMut(bool, Vec<u8>),
    ) -> Exit {
        let deadline = Instant::now() + command_timeout;
        let mut timed_out = false;
        let mut stopping = false;
        let mut exit = None;
        let mut out = [0u8; 8192];
        let mut err = [0u8; 8192];
        let mut out_open = true;
        let mut err_open = true;
        let mut sent_signal = None;
        let mut output_truncated = false;
        let mut signal_rx_open = true;
        while exit.is_none() || out_open || err_open {
            tokio::select! {
                result = self.child.wait(), if exit.is_none() => {
                    exit = Some(result);
                }
                result = self.stdout.read(&mut out), if out_open => {
                    match result {
                        Ok(size) if size != 0 => emit(false, out[..size].to_vec()),
                        result => {
                            out_open = false;
                            output_truncated |= result.is_err();
                        }
                    }
                }
                result = self.stderr.read(&mut err), if err_open => {
                    match result {
                        Ok(size) if size != 0 => emit(true, err[..size].to_vec()),
                        result => {
                            err_open = false;
                            output_truncated |= result.is_err();
                        }
                    }
                }
                action = signals.recv(), if signal_rx_open => {
                    match action {
                        Some(action) => {
                            let result = if exit.is_none() {
                                self.control.signal(action.signal).await
                            } else {
                                Err(ExecutionError::NotRunning)
                            };
                            if result.is_ok() {
                                sent_signal = Some(action.signal);
                            }
                            let _ = action.result.send(result);
                        }
                        None => signal_rx_open = false,
                    }
                }
                () = cancel.cancelled(), if !stopping => {
                    stopping = true;
                    if exit.is_none() {
                        if self.control.signal(9).await.is_err() {
                            let _ = self.child.start_kill();
                        }
                        sent_signal = Some(9);
                    }
                    output_truncated |= out_open || err_open;
                    out_open = false;
                    err_open = false;
                }
                () = sleep_until(deadline), if !stopping => {
                    stopping = true;
                    timed_out = exit.is_none();
                    if exit.is_none() {
                        if self.control.signal(9).await.is_err() {
                            let _ = self.child.start_kill();
                        }
                        sent_signal = Some(9);
                    }
                    output_truncated |= out_open || err_open;
                    out_open = false;
                    err_open = false;
                }
            }
        }
        let status = exit.and_then(Result::ok);
        let signal = status.as_ref().and_then(os_signal).or_else(|| {
            if matches!(self.control, ProcessControl::Docker(..)) {
                sent_signal
                    .filter(|signal| status.and_then(|status| status.code()) == Some(128 + signal))
            } else {
                None
            }
        });
        Exit {
            code: status
                .and_then(|status| status.code())
                .or_else(|| signal.map(|signal| 128 + signal))
                .unwrap_or(-1),
            status: match (timed_out, signal, status) {
                (true, _, _) => ProcessExitStatus::TimedOut,
                (_, Some(_), _) => ProcessExitStatus::Signaled,
                (_, _, Some(_)) => ProcessExitStatus::Exited,
                _ => ProcessExitStatus::Unknown,
            },
            signal,
            output_truncated,
        }
    }
}

fn os_signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

/// Parse SPACE's compact seconds, minutes, hours and days without floating-point rounding.
pub(crate) fn command_timeout(value: Option<&str>) -> Result<Duration, ExecutionError> {
    const DEFAULT: Duration = Duration::from_secs(300);
    let Some(value) = value else {
        return Ok(DEFAULT);
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid command timeout");
    let (number, unit) = value
        .split_at_checked(value.len().saturating_sub(1))
        .ok_or_else(invalid)?;
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(invalid().into()),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    let fraction = fraction.trim_end_matches('0');
    if value.len() > 24
        || whole.trim_start_matches('0').len() > 9
        || whole.is_empty()
        || number.ends_with('.')
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
        || fraction.len() > 11
    {
        return Err(invalid().into());
    }
    let whole = whole.parse::<u128>().map_err(|_| invalid())?;
    let split = 10u128.pow(fraction.len() as u32);
    let fraction = fraction.parse::<u128>().unwrap_or(0);
    let nanos = (whole * split + fraction) * multiplier * 1_000_000_000;
    if nanos == 0 || !nanos.is_multiple_of(split) {
        return Err(invalid().into());
    }
    let nanos = nanos / split;
    Ok(Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    ))
}
