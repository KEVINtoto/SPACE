use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::{HeaderValue, Method, Request, StatusCode, header};
use jiff::Timestamp;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, RequestBuilder, Response};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep, timeout};

use crate::{
    Error, SpaceConfig,
    config::{bearer, endpoint, proxy_target},
    error::{ErrorBody, HttpFailure},
    models::*,
    network_policy::NetworkPolicyV1,
    sse::{CommandEventStream, parse_events},
};

const MAX_ERROR_BYTES: usize = 64 * 1024;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
const SUSPEND_UPLOAD_CONFLICT: &str = "sandbox has a suspend-snapshot upload in flight; retry the DELETE after the snapshot finalizes";

/// Renew port sessions before dispatch when either expiration is this close.
pub const PORT_RENEWAL_MARGIN: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct SpaceClient {
    config: SpaceConfig,
    http: Client,
}

impl SpaceClient {
    pub fn new(config: SpaceConfig) -> Result<Self, Error> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self { config, http })
    }

    fn management(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, endpoint(&self.config.api_url, path))
            .header(header::AUTHORIZATION, self.config.authorization.clone())
            .header(header::ACCEPT, "application/json")
            .timeout(self.config.request_timeout)
    }

    pub async fn create_sandbox(
        &self,
        request: &CreateSandboxRequest,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.mutation(
            Method::POST,
            "/v1/sandboxes",
            Some(request),
            key,
            StatusCode::ACCEPTED,
        )
        .await
    }

    pub async fn list_sandboxes(&self, page: &PageQuery) -> Result<Page<Sandbox>, Error> {
        json_response(
            self.management(Method::GET, "/v1/sandboxes").query(page),
            StatusCode::OK,
        )
        .await
    }

    pub async fn get_sandbox(&self, sandbox_id: &str) -> Result<Sandbox, Error> {
        self.get(&sandbox_path(sandbox_id)?).await
    }

    pub async fn get_stats(&self, sandbox_id: &str) -> Result<SandboxStats, Error> {
        self.get(&format!("{}/stats", sandbox_path(sandbox_id)?))
            .await
    }

    pub async fn get_network_policy(&self, sandbox_id: &str) -> Result<NetworkPolicyV1, Error> {
        self.get(&format!("{}/network-policy", sandbox_path(sandbox_id)?))
            .await
    }

    pub async fn update_sandbox(
        &self,
        sandbox_id: &str,
        request: &UpdateSandboxRequest,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.mutation(
            Method::PATCH,
            &sandbox_path(sandbox_id)?,
            Some(request),
            key,
            StatusCode::ACCEPTED,
        )
        .await
    }

    pub async fn sandbox_action(
        &self,
        sandbox_id: &str,
        action: SandboxAction,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        if matches!(action, SandboxAction::Delete | SandboxAction::Unknown) {
            return Err(Error::InvalidInput(
                "use a supported sandbox lifecycle action",
            ));
        }
        let path = format!("{}:{}", sandbox_path(sandbox_id)?, action.as_str());
        self.mutation::<(), _>(Method::POST, &path, None, key, StatusCode::ACCEPTED)
            .await
    }

    pub async fn pause_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.sandbox_action(sandbox_id, SandboxAction::Pause, key)
            .await
    }

    pub async fn suspend_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.sandbox_action(sandbox_id, SandboxAction::Suspend, key)
            .await
    }

    pub async fn wake_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.sandbox_action(sandbox_id, SandboxAction::Wake, key)
            .await
    }

    pub async fn start_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.sandbox_action(sandbox_id, SandboxAction::Start, key)
            .await
    }

    pub async fn stop_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.sandbox_action(sandbox_id, SandboxAction::Stop, key)
            .await
    }

    pub async fn get_operation(&self, operation_id: &str) -> Result<OperationRecord, Error> {
        self.get(&format!("/v1/operations/{}", segment(operation_id)?))
            .await
    }

    pub async fn wait_operation(
        &self,
        operation_id: &str,
        budget: Duration,
    ) -> Result<OperationRecord, Error> {
        timeout(budget, async {
            loop {
                let delay = match self.get_operation(operation_id).await {
                    Ok(record) if record.id != operation_id => {
                        return Err(Error::Protocol(
                            "operation response ID differs from request",
                        ));
                    }
                    Ok(record) => match record.state {
                        OperationState::Succeeded => return Ok(record),
                        OperationState::Failed
                        | OperationState::Canceled
                        | OperationState::Expired => {
                            return Err(Error::OperationRejected(Box::new(record)));
                        }
                        OperationState::Queued
                        | OperationState::Running
                        | OperationState::Unknown => self.config.poll_interval,
                    },
                    Err(Error::Http(failure))
                        if failure.error.as_ref().is_some_and(|err| err.retryable) =>
                    {
                        failure.retry_after.unwrap_or(self.config.poll_interval)
                    }
                    Err(error) => return Err(error),
                };
                sleep(delay).await;
            }
        })
        .await
        .map_err(|_| Error::Deadline("operation polling"))?
    }

    /// Submit one DELETE and return its asynchronous operation handle.
    pub async fn request_delete_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
    ) -> Result<SandboxOperationResponse, Error> {
        self.mutation::<(), _>(
            Method::DELETE,
            &sandbox_path(sandbox_id)?,
            None,
            key,
            StatusCode::ACCEPTED,
        )
        .await
    }

    /// Wait for deletion, retrying only the Native suspend-upload conflict.
    pub async fn delete_sandbox(
        &self,
        sandbox_id: &str,
        key: &str,
        budget: Duration,
    ) -> Result<OperationRecord, Error> {
        let deadline = Instant::now() + budget;
        let mut attempt = 0u64;
        let mut request_key = key.to_owned();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let accepted = timeout(
                remaining,
                self.request_delete_sandbox(sandbox_id, &request_key),
            )
            .await
            .map_err(|_| Error::Deadline("sandbox deletion"))?;
            let result = match accepted {
                Ok(accepted) => {
                    self.wait_operation(
                        &accepted.operation_id,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            match result {
                Err(ref error) if suspend_upload_conflict(error) => {
                    // A failed operation is immutable. Use a different, reproducible key
                    // after the upload has had time to advance.
                    let delay = error
                        .http_failure()
                        .and_then(|failure| failure.retry_after)
                        .unwrap_or(Duration::from_secs(1))
                        .max(Duration::from_secs(1));
                    timeout(
                        deadline.saturating_duration_since(Instant::now()),
                        sleep(delay),
                    )
                    .await
                    .map_err(|_| Error::Deadline("sandbox deletion waiting for suspend upload"))?;
                    attempt += 1;
                    let hash = Sha256::digest(format!("{sandbox_id}:{attempt}:{key}"));
                    request_key = format!("delete-retry:{}", hex::encode(hash));
                }
                _ => return result,
            }
        }
    }

    pub async fn create_command(
        &self,
        sandbox_id: &str,
        command: &CreateCommandRequest,
        key: &str,
    ) -> Result<Command, Error> {
        command.validate()?;
        let path = format!("{}/commands", sandbox_path(sandbox_id)?);
        self.mutation(Method::POST, &path, Some(command), key, StatusCode::CREATED)
            .await
    }

    /// Attach once. The caller can pass the last consumed SSE ID to resume.
    pub async fn attach_command_events(
        &self,
        command: &Command,
        last_event_id: Option<&str>,
    ) -> Result<CommandEventStream, Error> {
        let attach = command.attach.as_ref().ok_or(Error::MissingAttachment)?;
        let path = format!(
            "/v1/sessions/{}/events",
            session_segment(&command.session_id)?
        );
        let advertised = attach
            .events_url
            .as_deref()
            .ok_or(Error::MissingAttachment)?;
        let url = self.config.attachment_url(advertised, &path)?;
        let mut request = self
            .http
            .get(url)
            .header(header::AUTHORIZATION, self.attachment_bearer(attach)?)
            .header(header::ACCEPT, "text/event-stream");
        if let Some(id) = last_event_id {
            if !id.bytes().all(|b| b.is_ascii_digit()) || id.parse::<i64>().is_err() {
                return Err(Error::InvalidInput("invalid Last-Event-ID"));
            }
            request = request.header("last-event-id", id);
        }
        let response = timeout(self.config.request_timeout, request.send())
            .await
            .map_err(|_| Error::Deadline("command attach"))??;
        let response = expect_status(response, StatusCode::OK).await?;
        check_media_type(&response, "text/event-stream")?;
        Ok(parse_events(response.bytes_stream()))
    }

    pub async fn list_processes(
        &self,
        sandbox_id: &str,
        page: &PageQuery,
    ) -> Result<Page<Process>, Error> {
        let path = format!("{}/processes", sandbox_path(sandbox_id)?);
        json_response(
            self.management(Method::GET, &path).query(page),
            StatusCode::OK,
        )
        .await
    }

    pub async fn get_process(&self, sandbox_id: &str, process_id: &str) -> Result<Process, Error> {
        self.get(&process_path(sandbox_id, process_id)?).await
    }

    pub async fn signal_process(
        &self,
        sandbox_id: &str,
        process_id: &str,
        signal: i32,
    ) -> Result<MutationResponse, Error> {
        if !(1..=64).contains(&signal) {
            return Err(Error::InvalidInput("signal must be between 1 and 64"));
        }
        let path = format!("{}:signal", process_path(sandbox_id, process_id)?);
        json_response(
            self.management(Method::POST, &path)
                .json(&ProcessSignalRequest { signal }),
            StatusCode::OK,
        )
        .await
    }

    pub async fn kill_process(
        &self,
        sandbox_id: &str,
        process_id: &str,
    ) -> Result<MutationResponse, Error> {
        let path = format!("{}:kill", process_path(sandbox_id, process_id)?);
        json_response(self.management(Method::POST, &path), StatusCode::OK).await
    }

    pub async fn stat_file(
        &self,
        sandbox_id: &str,
        file: &FileStatRequest,
    ) -> Result<FileStatResponse, Error> {
        self.file_json(sandbox_id, "stat", file, None).await
    }

    pub async fn list_files(
        &self,
        sandbox_id: &str,
        file: &FileListRequest,
    ) -> Result<FileListResponse, Error> {
        self.file_json(sandbox_id, "list", file, None).await
    }

    pub async fn read_file(
        &self,
        sandbox_id: &str,
        file: &FileReadRequest,
    ) -> Result<impl Stream<Item = Result<Bytes, Error>> + Send + use<>, Error> {
        file.validate()?;
        let path = format!("{}/files:read", sandbox_path(sandbox_id)?);
        let response = self
            .management(Method::POST, &path)
            .json(file)
            .send()
            .await?;
        let response = expect_status(response, StatusCode::OK).await?;
        check_media_type(&response, "application/octet-stream")?;
        let mut remaining = file.length;
        if response
            .content_length()
            .is_some_and(|size| size > remaining)
        {
            return Err(Error::Protocol("file response exceeds requested length"));
        }
        let mut stream = response.bytes_stream();
        Ok(async_stream::try_stream! {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                remaining = remaining.checked_sub(chunk.len() as u64)
                    .ok_or(Error::Protocol("file response exceeds requested length"))?;
                yield chunk;
            }
        })
    }

    pub async fn write_file(
        &self,
        sandbox_id: &str,
        file: &FileWriteRequest,
        key: &str,
    ) -> Result<FileWriteResponse, Error> {
        file.validate()?;
        self.file_json(sandbox_id, "write", file, Some(key)).await
    }

    pub async fn write_file_batch(
        &self,
        sandbox_id: &str,
        files: &FileWriteBatchRequest,
        key: &str,
    ) -> Result<FileWriteBatchResponse, Error> {
        files.validate()?;
        self.file_json(sandbox_id, "write_batch", files, Some(key))
            .await
    }

    pub async fn mkdir(
        &self,
        sandbox_id: &str,
        directory: &FileMkdirRequest,
        key: &str,
    ) -> Result<MutationResponse, Error> {
        self.file_json(sandbox_id, "mkdir", directory, Some(key))
            .await
    }

    pub async fn remove_file(
        &self,
        sandbox_id: &str,
        file: &FileRemoveRequest,
        key: &str,
    ) -> Result<MutationResponse, Error> {
        self.file_json(sandbox_id, "remove", file, Some(key)).await
    }

    pub async fn rename_file(
        &self,
        sandbox_id: &str,
        file: &FileRenameRequest,
        key: &str,
    ) -> Result<MutationResponse, Error> {
        self.file_json(sandbox_id, "rename", file, Some(key)).await
    }

    pub async fn create_port_session(
        &self,
        sandbox_id: &str,
        port: &CreatePortSessionRequest,
        key: &str,
    ) -> Result<Session, Error> {
        if port.port == 0 {
            return Err(Error::InvalidInput("port must be nonzero"));
        }
        let path = format!("{}/port-sessions", sandbox_path(sandbox_id)?);
        self.mutation(Method::POST, &path, Some(port), key, StatusCode::CREATED)
            .await
    }

    /// Prepare a lease before dispatch. When renewal is needed, use a fresh key
    /// that can be reused if the same creation attempt has an ambiguous outcome.
    pub async fn prepare_port_session(
        &self,
        sandbox_id: &str,
        port: u16,
        current: Option<&Session>,
        renewal_key: &str,
    ) -> Result<Session, Error> {
        if let Some(session) = current
            && session.sandbox_id == sandbox_id
            && session.target_port == Some(port)
            && !session.needs_renewal_at(Timestamp::now(), PORT_RENEWAL_MARGIN)
        {
            self.port_attachment(session)?;
            return Ok(session.clone());
        }
        let request = CreatePortSessionRequest {
            port,
            protocol: PortProtocol::Http,
        };
        let session = self
            .create_port_session(sandbox_id, &request, renewal_key)
            .await?;
        if session.sandbox_id != sandbox_id || session.target_port != Some(port) {
            return Err(Error::Protocol(
                "port session response has the wrong target",
            ));
        }
        self.port_attachment(&session)?;
        if session.needs_renewal_at(Timestamp::now(), PORT_RENEWAL_MARGIN) {
            return Err(Error::RenewalRequired);
        }
        Ok(session)
    }

    pub async fn revoke_session(
        &self,
        sandbox_id: &str,
        session_id: &str,
    ) -> Result<Session, Error> {
        let path = format!(
            "{}/sessions/{}",
            sandbox_path(sandbox_id)?,
            segment(session_id)?
        );
        json_response(self.management(Method::DELETE, &path), StatusCode::OK).await
    }

    /// Send one proxy request. Preserve the upstream status and body, including
    /// guest 401 and 404 responses. The caller owns any replay decision.
    pub async fn proxy_request<B: Into<reqwest::Body>>(
        &self,
        session: &Session,
        request: Request<B>,
    ) -> Result<Response, Error> {
        let (base, auth) = self.port_attachment(session)?;
        let margin = if request.method().is_safe() {
            Duration::ZERO
        } else {
            PORT_RENEWAL_MARGIN
        };
        if session.needs_renewal_at(Timestamp::now(), margin) {
            return Err(Error::RenewalRequired);
        }
        let (mut parts, body) = request.into_parts();
        if parts.uri.scheme().is_some() || parts.uri.authority().is_some() {
            return Err(Error::InvalidInput(
                "port proxy requires an origin-form path",
            ));
        }
        let target = parts
            .uri
            .path_and_query()
            .ok_or(Error::InvalidInput("port proxy requires a path"))?;
        let url = proxy_target(&base, target)?;
        parts.headers.remove(header::AUTHORIZATION);
        parts.headers.remove(header::PROXY_AUTHORIZATION);
        parts.headers.remove(header::HOST);
        let response = self
            .http
            .request(parts.method, url)
            .headers(parts.headers)
            .header(header::AUTHORIZATION, auth)
            .timeout(self.config.request_timeout)
            .body(body)
            .send()
            .await?;
        Ok(response)
    }

    fn port_attachment(&self, session: &Session) -> Result<(url::Url, HeaderValue), Error> {
        if session.kind != SessionKind::Port || session.target_protocol.as_deref() != Some("http") {
            return Err(Error::InvalidInput(
                "HTTP proxy requires an HTTP port session",
            ));
        }
        let attach = session.attach.as_ref().ok_or(Error::MissingAttachment)?;
        let path = format!("/v1/sessions/{}/proxy", session_segment(&session.id)?);
        let url = self.config.attachment_url(&attach.url, &path)?;
        Ok((url, self.attachment_bearer(attach)?))
    }

    fn attachment_bearer(&self, attach: &AttachInfo) -> Result<HeaderValue, Error> {
        if !attach
            .token_transport
            .iter()
            .any(|transport| transport == "authorization_header")
        {
            return Err(Error::MissingAttachment);
        }
        let auth = bearer(&attach.token).map_err(|_| Error::MissingAttachment)?;
        if auth == self.config.authorization {
            return Err(Error::MissingAttachment);
        }
        Ok(auth)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        json_response(self.management(Method::GET, path), StatusCode::OK).await
    }

    async fn mutation<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
        key: &str,
        status: StatusCode,
    ) -> Result<T, Error> {
        let mut request = self
            .management(method, path)
            .header("idempotency-key", idempotency_header(key)?);
        if let Some(body) = body {
            request = request.json(body);
        }
        json_response(request, status).await
    }

    async fn file_json<B: Serialize, T: DeserializeOwned>(
        &self,
        sandbox_id: &str,
        action: &str,
        body: &B,
        key: Option<&str>,
    ) -> Result<T, Error> {
        let path = format!("{}/files:{action}", sandbox_path(sandbox_id)?);
        match key {
            Some(key) => {
                self.mutation(Method::POST, &path, Some(body), key, StatusCode::OK)
                    .await
            }
            None => {
                json_response(
                    self.management(Method::POST, &path).json(body),
                    StatusCode::OK,
                )
                .await
            }
        }
    }
}

fn suspend_upload_conflict(error: &Error) -> bool {
    match error {
        Error::OperationRejected(record) => {
            record.state == OperationState::Failed
                && record.terminal_error_code.as_deref() == Some("conflict")
                && record
                    .terminal_error
                    .as_ref()
                    .and_then(|error| error["message"].as_str())
                    == Some(SUSPEND_UPLOAD_CONFLICT)
        }
        Error::Http(failure) if failure.status == StatusCode::CONFLICT => failure
            .error
            .as_ref()
            .is_some_and(|err| err.code == "conflict" && err.message == SUSPEND_UPLOAD_CONFLICT),
        _ => false,
    }
}

fn idempotency_header(key: &str) -> Result<HeaderValue, Error> {
    if key.is_empty() || key.len() > 1024 {
        return Err(Error::InvalidInput(
            "Idempotency-Key must contain 1–1024 printable ASCII bytes or tabs",
        ));
    }
    // HeaderValue allows obs-text; SPACE's idempotency grammar does not.
    if !key
        .bytes()
        .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
    {
        return Err(Error::InvalidInput(
            "Idempotency-Key must contain 1–1024 printable ASCII bytes or tabs",
        ));
    }
    HeaderValue::from_str(key).map_err(|_| Error::InvalidInput("invalid Idempotency-Key"))
}

const SEGMENT_ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn segment(id: &str) -> Result<String, Error> {
    if id.is_empty() || id == "." || id == ".." || id.contains('\0') {
        return Err(Error::InvalidInput("invalid resource ID"));
    }
    Ok(utf8_percent_encode(id, SEGMENT_ENCODE).to_string())
}

fn session_segment(id: &str) -> Result<&str, Error> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::InvalidInput("invalid session ID"));
    }
    Ok(id)
}

fn sandbox_path(sandbox_id: &str) -> Result<String, Error> {
    Ok(format!("/v1/sandboxes/{}", segment(sandbox_id)?))
}

fn process_path(sandbox_id: &str, process_id: &str) -> Result<String, Error> {
    Ok(format!(
        "{}/processes/{}",
        sandbox_path(sandbox_id)?,
        segment(process_id)?
    ))
}

async fn json_response<T: DeserializeOwned>(
    request: RequestBuilder,
    status: StatusCode,
) -> Result<T, Error> {
    let response = expect_status(request.send().await?, status).await?;
    check_media_type(&response, "application/json")?;
    Ok(serde_json::from_slice(
        &read_bounded(response, MAX_JSON_BYTES).await?,
    )?)
}

fn check_media_type(response: &Response, expected: &'static str) -> Result<(), Error> {
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
    {
        Ok(())
    } else {
        Err(Error::Protocol("unexpected response Content-Type"))
    }
}

async fn expect_status(response: Response, expected: StatusCode) -> Result<Response, Error> {
    let status = response.status();
    if status == expected {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.parse().ok())
        .map(Duration::from_secs);
    let error = read_bounded(response, MAX_ERROR_BYTES)
        .await
        .ok()
        .and_then(|body| serde_json::from_slice::<ErrorBody>(&body).ok())
        .map(ErrorBody::into_failure);
    Err(Error::Http(Box::new(HttpFailure {
        status,
        error,
        retry_after,
    })))
}

async fn read_bounded(mut response: Response, max: usize) -> Result<Vec<u8>, Error> {
    if response
        .content_length()
        .is_some_and(|size| size > max as u64)
    {
        return Err(Error::Protocol("response exceeds size limit"));
    }
    let mut result = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > max - result.len() {
            return Err(Error::Protocol("response exceeds size limit"));
        }
        result.extend_from_slice(&chunk);
    }
    Ok(result)
}
