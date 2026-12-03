use std::{collections::BTreeMap, net::SocketAddr};

use tokio::process::Command;

use super::{ExecutionError, VecDeque};

/// A disposable Linux test container provisioned by the caller.
#[derive(Clone, Debug)]
pub struct DockerTarget {
    pub(crate) container: String,
    pub(crate) ports: BTreeMap<u16, SocketAddr>,
}

impl DockerTarget {
    pub fn new(
        container: impl Into<String>,
        ports: BTreeMap<u16, SocketAddr>,
    ) -> Result<Self, ExecutionError> {
        let container = container.into();
        if !container
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !container
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || ports
                .iter()
                .any(|(&port, addr)| port == 0 || addr.port() == 0 || !addr.ip().is_loopback())
        {
            return Err(ExecutionError::DockerTarget);
        }
        Ok(Self { container, ports })
    }

    pub(super) fn command(&self, user: Option<&str>, stdin: bool) -> Command {
        let mut command = Command::new("docker");
        command
            .arg("exec")
            .arg("--user")
            .arg(user.unwrap_or("user"));
        if stdin {
            command.arg("-i");
        }
        command
    }

    pub(super) fn exec(&self, user: Option<&str>, stdin: bool) -> Command {
        let mut command = self.command(user, stdin);
        command.arg(&self.container);
        command
    }
}

/// Assigns one pre-provisioned container to each simulated sandbox. Containers
/// are consumed once and remain under the test harness's ownership.
pub struct DockerSandboxBackend {
    pub(super) targets: VecDeque<DockerTarget>,
}

impl DockerSandboxBackend {
    pub fn new(targets: Vec<DockerTarget>) -> Result<Self, ExecutionError> {
        let mut containers = std::collections::HashSet::new();
        if targets
            .iter()
            .any(|target| !containers.insert(target.container.as_str()))
        {
            return Err(ExecutionError::DockerTarget);
        }
        Ok(Self {
            targets: targets.into(),
        })
    }
}
