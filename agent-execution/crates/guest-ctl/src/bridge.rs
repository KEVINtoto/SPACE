use std::{ffi::OsString, time::Duration};

use agent_guest_ctl::spool::{Spool, SpoolError};
use agent_sandbox_protocol::{
    guest::{BRIDGE_INLINE_BYTES, BRIDGE_MAX_BYTES, BridgeReply, GUEST_TOKEN_HEADER},
    policy::MAX_TIMEOUT_MS,
};
use reqwest::{
    Client, Method, Request, Response,
    header::{self, HeaderValue},
};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub(crate) enum BridgeError {
    #[error("{0}")]
    Arguments(&'static str),
    #[error(transparent)]
    Spool(#[from] SpoolError),
    #[error("guest bridge worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("guest HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("guest response exceeds the bridge byte limit")]
    ResponseTooLarge,
    #[error("guest response is not valid JSON")]
    InvalidResponse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Service {
    Browser,
    Computer,
}

impl Service {
    fn origin(self) -> &'static str {
        match self {
            Self::Browser => "http://127.0.0.1:891",
            Self::Computer => "http://127.0.0.1:892",
        }
    }

    fn action_path(self) -> &'static str {
        match self {
            Self::Browser => "/v1/browser/action",
            Self::Computer => "/v1/computer/action",
        }
    }
}

#[derive(Debug)]
enum Operation {
    Health,
    VerifyAuth,
    SetPolicy(RequestFile),
    Action(RequestFile),
    Cancel(Uuid),
}

#[derive(Debug)]
struct RequestFile {
    path: String,
    unlink: bool,
}

#[derive(Debug)]
struct Command {
    service: Service,
    operation: Operation,
}

impl Command {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, BridgeError> {
        let mut service = None;
        let mut operation = None;
        let mut request_file = None;
        let mut action_id = None;
        let mut unlink = false;
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let slot = match flag.to_str() {
                Some("--service") => &mut service,
                Some("--op") => &mut operation,
                Some("--request-file") => &mut request_file,
                Some("--action-id") => &mut action_id,
                Some("--unlink-request") if !unlink => {
                    unlink = true;
                    continue;
                }
                _ => return Err(BridgeError::Arguments("unknown or repeated flag")),
            };
            if slot.is_some() {
                return Err(BridgeError::Arguments("flag was specified more than once"));
            }
            *slot = Some(
                args.next()
                    .and_then(|value| value.into_string().ok())
                    .filter(|value| !value.is_empty() && !value.starts_with("--"))
                    .ok_or(BridgeError::Arguments("flag requires a value"))?,
            );
        }

        let service = match service.as_deref() {
            Some("browser") => Service::Browser,
            Some("computer") => Service::Computer,
            _ => {
                return Err(BridgeError::Arguments(
                    "--service must be browser or computer",
                ));
            }
        };
        let operation = match (operation.as_deref(), request_file, action_id, unlink) {
            (Some("health"), None, None, false) => Operation::Health,
            (Some("verify-auth"), None, None, false) => Operation::VerifyAuth,
            (Some("action"), Some(path), None, unlink) => {
                Operation::Action(RequestFile { path, unlink })
            }
            (Some("set-policy"), Some(path), None, unlink) if service == Service::Browser => {
                Operation::SetPolicy(RequestFile { path, unlink })
            }
            (Some("cancel"), None, Some(action_id), false) => {
                let id = Uuid::parse_str(&action_id)
                    .ok()
                    .filter(|id| id.to_string() == action_id)
                    .ok_or(BridgeError::Arguments(
                        "--action-id must be a canonical UUID",
                    ))?;
                Operation::Cancel(id)
            }
            _ => return Err(BridgeError::Arguments("unsupported operation or flags")),
        };
        Ok(Self { service, operation })
    }

    fn request(self, client: &Client, spool: &Spool<'_>) -> Result<Request, BridgeError> {
        let health = matches!(self.operation, Operation::Health);
        let (method, path, file, timeout) = match self.operation {
            Operation::Health => (Method::GET, "/healthz".into(), None, Duration::from_secs(5)),
            Operation::VerifyAuth => (
                Method::GET,
                "/v1/auth/verify".into(),
                None,
                Duration::from_secs(5),
            ),
            Operation::SetPolicy(file) => (
                Method::PUT,
                "/v1/policy".into(),
                Some(file),
                Duration::from_secs(10),
            ),
            Operation::Action(file) => (
                Method::POST,
                self.service.action_path().into(),
                Some(file),
                Duration::from_millis(MAX_TIMEOUT_MS) + Duration::from_secs(5),
            ),
            Operation::Cancel(id) => (
                Method::POST,
                format!("/v1/actions/{id}:cancel"),
                None,
                Duration::from_secs(10),
            ),
        };
        let mut request = client
            .request(method, format!("{}{path}", self.service.origin()))
            .header(header::ACCEPT, "application/json")
            .timeout(timeout);
        if !health {
            let token = spool.read_token()?;
            let mut token =
                HeaderValue::from_bytes(&token).map_err(|_| SpoolError::InvalidToken)?;
            token.set_sensitive(true);
            request = request.header(GUEST_TOKEN_HEADER, token);
        }
        if let Some(file) = file {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(spool.read_request(&file.path, file.unlink)?);
        }
        Ok(request.build()?)
    }
}

pub(crate) async fn run(args: impl IntoIterator<Item = OsString>) -> Result<Vec<u8>, BridgeError> {
    let command = Command::parse(args)?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .build()?;
    let request = tokio::task::spawn_blocking({
        let client = client.clone();
        move || command.request(&client, &Spool::guest())
    })
    .await??;
    let (status_code, bytes) = receive(client.execute(request).await?).await?;
    tokio::task::spawn_blocking(move || encode_reply(status_code, &bytes, &Spool::guest())).await?
}

async fn receive(mut response: Response) -> Result<(u16, Vec<u8>), BridgeError> {
    if response
        .content_length()
        .is_some_and(|len| len > BRIDGE_MAX_BYTES as u64)
    {
        return Err(BridgeError::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > BRIDGE_MAX_BYTES - bytes.len() {
            return Err(BridgeError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((response.status().as_u16(), bytes))
}

fn encode_reply(status_code: u16, bytes: &[u8], spool: &Spool<'_>) -> Result<Vec<u8>, BridgeError> {
    let body = serde_json::from_slice(bytes).map_err(|_| BridgeError::InvalidResponse)?;
    let reply = serde_json::to_vec(&BridgeReply { status_code, body })
        .map_err(|_| BridgeError::InvalidResponse)?;
    if reply.len() <= BRIDGE_INLINE_BYTES {
        return Ok(reply);
    }
    let file = spool.store_response(&reply)?;
    serde_json::to_vec(&file).map_err(|_| BridgeError::InvalidResponse)
}

#[cfg(test)]
mod tests;
