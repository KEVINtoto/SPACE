use std::{collections::HashSet, time::Duration};

use agent_sandbox_protocol::{
    BrowserAction, RunBrowserInput, ToolCallResponse, ToolCallStatus, ToolError, ToolErrorCode,
    guest::{
        ActionOutcome, ActionReceipt, BRIDGE_MAX_BYTES, BROWSER_DOWNLOADS_DIR, BROWSER_UPLOADS_DIR,
        BridgeReply, BrowserActionRequest, BrowserActionResponse, BrowserArtifact,
    },
    policy::{BusyPolicy, MAX_FILE_BYTES, MAX_TIMEOUT_MS, base64_size},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::StatusCode;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::{
    Gateway, GatewayError, SandboxRole,
    error::tool_error,
    state::{response_for, validate_id},
    store::CallRow,
    transport::{BrowserConnection, GuestOperation},
};

const BROWSER_USER: &str = "agentbrowser";
const SCREENSHOT_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug)]
struct Interrupted(ToolErrorCode);

impl Interrupted {
    fn error(&self) -> ToolError {
        match self.0 {
            ToolErrorCode::Cancelled => tool_error(self.0, "browser call cancelled", false),
            ToolErrorCode::Timeout => tool_error(self.0, "browser call deadline elapsed", false),
            _ => tool_error(
                self.0,
                "browser action outcome could not be confirmed",
                false,
            ),
        }
    }
}

pub(crate) fn interrupted_browser_call(row: &CallRow) -> ToolCallResponse {
    let mut response = response_for(row);
    record_error(
        &mut response,
        Interrupted(ToolErrorCode::OutcomeUnknown).error(),
    );
    response
}

impl Gateway {
    pub(crate) async fn execute_browser(
        &self,
        row: &CallRow,
        input: RunBrowserInput,
        cancel: &CancellationToken,
    ) -> Result<ToolCallResponse, GatewayError> {
        let start = Instant::now();
        let mut response = response_for(row);
        if let Err(error) = self
            .execute_browser_call(row, input, cancel, &mut response)
            .await
        {
            record_error(&mut response, error);
        }
        response.usage.wall_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(response)
    }

    async fn execute_browser_call(
        &self,
        row: &CallRow,
        input: RunBrowserInput,
        cancel: &CancellationToken,
        response: &mut ToolCallResponse,
    ) -> Result<(), ToolError> {
        let quotas = &self.0.config.quotas;
        validate_input(&input, quotas.max_artifacts).map_err(|error| error.tool_error())?;
        let imports = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Interrupted(ToolErrorCode::Cancelled).error()),
            result = self.browser_imports(row, &input) => result.map_err(|error| error.tool_error())?,
        };
        let lease = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Interrupted(ToolErrorCode::Cancelled).error()),
            result = self.tool_lease(&row.workspace_id, SandboxRole::Ui) => result.map_err(|error| error.tool_error())?,
        };
        response.sandbox_id = Some(lease.sandbox.clone());
        let mut ui = match self.0.config.ui_busy_policy {
            BusyPolicy::Reject => lease
                .gate
                .ui
                .try_lock()
                .map_err(|_| GatewayError::InFlight.tool_error())?,
            BusyPolicy::Wait => tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Interrupted(ToolErrorCode::Cancelled).error()),
                lock = lease.gate.ui.lock() => lock,
            },
        };
        let guest = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Interrupted(ToolErrorCode::Cancelled).error()),
            result = self.prepare_browser(&lease.sandbox, lease.role, &mut ui) => result.map_err(|error| error.tool_error())?,
        };
        self.recover_ui_gate(row, &guest).await?;

        let create_context = matches!(input.action, BrowserAction::CreateContext { .. });
        let close_context = matches!(input.action, BrowserAction::CloseContext);
        let mut context = input.context_id;
        let implicit = !create_context && context.is_none();
        if implicit {
            context = self
                .0
                .store
                .default_browser_context(&row.workspace_id)
                .await
                .map_err(store_error)?;
            if context.is_none() && (close_context || input.page_id.is_some()) {
                return Err(session_expired());
            }
        }
        let action = BrowserDispatch {
            gateway: self,
            row,
            guest: &guest,
            deadline: Instant::now() + Duration::from_millis(input.timeout_ms),
            cancel,
        };
        let request_json_size = serde_json::to_vec(&input.action)
            .map_err(|_| GatewayError::Internal.tool_error())?
            .len();
        // Leave room for the gateway-assigned action envelope.
        if request_json_size > BRIDGE_MAX_BYTES - 1024 {
            return Err(
                GatewayError::Quota("browser action exceeds the guest request limit").tool_error(),
            );
        }
        if cancel.is_cancelled()
            || !self
                .0
                .store
                .dispatch(&row.call_id, &lease.sandbox, None)
                .await
                .map_err(store_error)?
        {
            return Err(Interrupted(ToolErrorCode::Cancelled).error());
        }

        let mut uploaded = Vec::with_capacity(imports.len());
        for (path, bytes) in imports {
            let size = bytes.len() as u64;
            action.stage_upload(&path, &bytes).await?;
            response.usage.input_bytes += size;
            uploaded.push(path);
        }
        if implicit && context.is_none() {
            let created = action
                .send(None, None, BrowserAction::CreateContext { viewport: None })
                .await?;
            let id = created.context_id.ok_or_else(invalid_receipt)?;
            self.0
                .store
                .record_browser_context(&row.workspace_id, lease.role, &id)
                .await
                .map_err(store_error)?;
            context = Some(id);
        }

        response.usage.input_bytes += request_json_size as u64;
        let selected_page = input.page_id;
        let guest_result = action
            .send(context.clone(), selected_page.clone(), input.action)
            .await;
        let result = match guest_result {
            Ok(result) => result,
            Err(error) => {
                if error.code == ToolErrorCode::SessionExpired
                    && implicit
                    && selected_page.is_none()
                    && let Some(id) = &context
                {
                    self.0
                        .store
                        .remove_browser_context(&row.workspace_id, id)
                        .await
                        .map_err(store_error)?;
                }
                return Err(error);
            }
        };
        if create_context {
            let id = result.context_id.as_deref().ok_or_else(invalid_receipt)?;
            self.0
                .store
                .record_browser_context(&row.workspace_id, lease.role, id)
                .await
                .map_err(store_error)?;
        } else if close_context && let Some(id) = &context {
            self.0
                .store
                .remove_browser_context(&row.workspace_id, id)
                .await
                .map_err(store_error)?;
        }
        let collect_deadline = action
            .deadline
            .max(Instant::now() + self.0.config.process_control_timeout);
        timeout_at(
            collect_deadline,
            self.browser_artifacts(&guest, &result, response),
        )
        .await
        .map_err(|_| Interrupted(ToolErrorCode::Timeout).error())??;
        let origin = result
            .result
            .get("url")
            .and_then(Value::as_str)
            .and_then(url_origin);
        let downloads: Vec<_> = result
            .artifacts
            .iter()
            .filter_map(|artifact| match artifact {
                BrowserArtifact::Download { name, .. } => Some(name.as_str()),
                BrowserArtifact::Screenshot { .. } => None,
            })
            .collect();
        response.result = json!({
            "context_id": result.context_id,
            "page_id": result.page_id,
            "url_origin": origin,
            "downloads": downloads,
            "uploads": uploaded,
            "data": result.result,
        });
        response.usage.sandbox_snapshot = self.sample_sandbox(&lease.sandbox).await;
        response.status = ToolCallStatus::Succeeded;
        Ok(())
    }

    async fn recover_ui_gate(
        &self,
        row: &CallRow,
        guest: &BrowserConnection,
    ) -> Result<(), ToolError> {
        let Some(pending) = self
            .0
            .store
            .pending_ui_action(&row.workspace_id)
            .await
            .map_err(store_error)?
        else {
            return Ok(());
        };
        let id = pending.action_id().map_err(store_error)?;
        if pending.sandbox_id == guest.sandbox
            && pending.boot_id().map_err(store_error)? == guest.auth.boot_id
            && confirm_cancel(guest, id, self.0.config.process_control_timeout)
                .await
                .is_none()
        {
            return Err(tool_error(
                ToolErrorCode::SandboxUnavailable,
                "previous browser action is awaiting guest recovery",
                true,
            ));
        }
        self.0
            .store
            .clear_ui_action(&row.workspace_id, id)
            .await
            .map_err(store_error)
    }

    async fn browser_imports(
        &self,
        row: &CallRow,
        input: &RunBrowserInput,
    ) -> Result<Vec<(String, Bytes)>, GatewayError> {
        let mut paths = HashSet::new();
        let mut imports = Vec::with_capacity(input.import_artifacts.len());
        let mut total = 0;
        let upload = Uuid::now_v7();
        for import in &input.import_artifacts {
            validate_id(&import.artifact_id, "invalid artifact ID")?;
            let name = import.path.as_deref().unwrap_or(&import.artifact_id);
            if name.len() > 1024 || name.split('/').any(|segment| !safe_component(segment)) {
                return Err(GatewayError::Invalid("invalid browser upload path"));
            }
            if !paths.insert(name) {
                return Err(GatewayError::Invalid("duplicate browser upload path"));
            }
            let meta = self
                .0
                .artifacts
                .metadata(self.tenant(), &import.artifact_id)
                .await?;
            total += meta.size_bytes.min((MAX_FILE_BYTES + 1) as u64);
            if meta.size_bytes > MAX_FILE_BYTES as u64
                || total > self.0.config.quotas.max_artifact_bytes as u64
            {
                return Err(GatewayError::Quota(
                    "browser uploads exceed the artifact byte limit",
                ));
            }
            let artifact = self
                .0
                .artifacts
                .read(self.tenant(), &import.artifact_id)
                .await?;
            imports.push((
                format!("{BROWSER_UPLOADS_DIR}/{}/{upload}/{name}", row.workspace_id),
                artifact.data,
            ));
        }
        Ok(imports)
    }

    async fn browser_artifacts(
        &self,
        guest: &BrowserConnection,
        result: &BrowserActionResponse,
        response: &mut ToolCallResponse,
    ) -> Result<(), ToolError> {
        let quotas = &self.0.config.quotas;
        if result.artifacts.len() > quotas.max_artifacts {
            return Err(GatewayError::Quota("browser artifact count exceeded").tool_error());
        }
        let mut remaining = quotas.max_artifact_bytes;
        for artifact in &result.artifacts {
            let (data, name, path) = match artifact {
                BrowserArtifact::Screenshot { data_base64 } => {
                    let limit = remaining.min(MAX_FILE_BYTES);
                    let data = base64_size(data_base64, limit).map_err(|_| {
                        GatewayError::Quota("browser screenshot exceeds its limit").tool_error()
                    })?;
                    let bytes = STANDARD
                        .decode(data_base64)
                        .map_err(|_| invalid_receipt())?;
                    if data != bytes.len() || !bytes.starts_with(SCREENSHOT_SIGNATURE) {
                        return Err(invalid_receipt());
                    }
                    (bytes, "screenshot.png", None)
                }
                BrowserArtifact::Download { file_id, name } => {
                    let context = result.context_id.as_deref().ok_or_else(invalid_receipt)?;
                    let uuid: Uuid = file_id.parse().map_err(|_| invalid_receipt())?;
                    if !uuid.to_string().eq_ignore_ascii_case(file_id) || !safe_component(context) {
                        return Err(invalid_receipt());
                    }
                    let path = format!("{BROWSER_DOWNLOADS_DIR}/{context}/{file_id}");
                    let bytes = guest
                        .read_guest_file(&path, BROWSER_USER, remaining.min(MAX_FILE_BYTES))
                        .await
                        .map_err(|_| {
                            tool_error(
                                ToolErrorCode::GuestError,
                                "could not collect browser download within the artifact limit",
                                false,
                            )
                        })?;
                    (bytes, name.as_str(), Some(path))
                }
            };
            remaining -= data.len();
            response.usage.output_bytes += data.len() as u64;
            response.artifacts.push(
                self.0
                    .artifacts
                    .put(self.tenant(), Bytes::from(data), name)
                    .await
                    .map_err(|error| GatewayError::from(error).tool_error())?,
            );
            if let Some(path) = path
                && guest.remove_guest_file(&path, BROWSER_USER).await.is_err()
            {
                response
                    .warnings
                    .push("browser download staging cleanup failed".to_owned());
            }
        }
        Ok(())
    }
}

struct BrowserDispatch<'a> {
    gateway: &'a Gateway,
    row: &'a CallRow,
    guest: &'a BrowserConnection,
    deadline: Instant,
    cancel: &'a CancellationToken,
}

impl BrowserDispatch<'_> {
    async fn stage_upload(&self, path: &str, data: &[u8]) -> Result<(), ToolError> {
        if self.cancel.is_cancelled() {
            return Err(Interrupted(ToolErrorCode::Cancelled).error());
        }
        match timeout_at(
            self.deadline,
            self.guest.write_guest_file(path, data, BROWSER_USER, true),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error))
                if error
                    .http_failure()
                    .is_some_and(|failure| failure.status.is_client_error()) =>
            {
                Err(tool_error(
                    ToolErrorCode::GuestError,
                    "browser upload was rejected",
                    false,
                ))
            }
            _ => Err(Interrupted(ToolErrorCode::OutcomeUnknown).error()),
        }
    }

    async fn send(
        &self,
        context: Option<String>,
        page: Option<String>,
        action: BrowserAction,
    ) -> Result<BrowserActionResponse, ToolError> {
        if self.cancel.is_cancelled() {
            return Err(Interrupted(ToolErrorCode::Cancelled).error());
        }
        let allowance = self.deadline.saturating_duration_since(Instant::now());
        if allowance.is_zero() {
            return Err(Interrupted(ToolErrorCode::Timeout).error());
        }
        let action_id = Uuid::now_v7();
        let request = BrowserActionRequest {
            action_id,
            boot_id: self.guest.auth.boot_id,
            policy_version: self
                .guest
                .auth
                .policy_version
                .clone()
                .ok_or_else(invalid_receipt)?,
            context_id: context,
            page_id: page,
            timeout_ms: (allowance.as_millis() as u64).clamp(1, MAX_TIMEOUT_MS),
            action,
        };
        let body = serde_json::to_vec(&request).map_err(|_| invalid_receipt())?;
        let guest = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Interrupted(ToolErrorCode::Cancelled).error()),
            result = timeout_at(self.deadline, self.guest.renew()) => match result {
                Ok(Ok(guest)) => guest,
                Ok(Err(_)) => return Err(GatewayError::Unavailable.tool_error()),
                Err(_) => return Err(Interrupted(ToolErrorCode::Timeout).error()),
            },
        };
        let store = &self.gateway.0.store;
        store
            .record_ui_action(
                &self.row.workspace_id,
                &self.guest.sandbox,
                self.guest.auth.boot_id,
                action_id,
            )
            .await
            .map_err(store_error)?;
        let operation = guest.call(GuestOperation::Action(action_id), body, allowance);
        let result = tokio::select! {
            biased;
            reply = timeout_at(self.deadline, operation) => match reply {
                Ok(Ok(reply)) => decode_receipt(reply, action_id, guest.auth.boot_id).ok_or(Interrupted(ToolErrorCode::OutcomeUnknown)),
                Ok(Err(_)) => Err(Interrupted(ToolErrorCode::OutcomeUnknown)),
                Err(_) => Err(Interrupted(ToolErrorCode::Timeout)),
            },
            () = self.cancel.cancelled() => Err(Interrupted(ToolErrorCode::Cancelled)),
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(reason) => {
                let confirmation = confirm_cancel(
                    &guest,
                    action_id,
                    self.gateway.0.config.process_control_timeout,
                )
                .await;
                guest.clean_action_spool(action_id).await;
                let Some(outcome) = confirmation else {
                    return Err(Interrupted(ToolErrorCode::OutcomeUnknown).error());
                };
                store
                    .clear_ui_action(&self.row.workspace_id, action_id)
                    .await
                    .map_err(store_error)?;
                if reason.0 == ToolErrorCode::OutcomeUnknown
                    || matches!(
                        outcome,
                        ActionOutcome::NotFound
                            | ActionOutcome::Failed {
                                error: ToolError {
                                    code: ToolErrorCode::Cancelled,
                                    ..
                                }
                            }
                    )
                {
                    return Err(reason.error());
                }
                return action_result(outcome);
            }
        };
        if outcome_uncertain(&outcome) {
            return Err(Interrupted(ToolErrorCode::OutcomeUnknown).error());
        }
        store
            .clear_ui_action(&self.row.workspace_id, action_id)
            .await
            .map_err(store_error)?;
        action_result(outcome)
    }
}

async fn confirm_cancel(
    guest: &BrowserConnection,
    id: Uuid,
    limit: Duration,
) -> Option<ActionOutcome> {
    let reply = timeout(limit, async {
        guest
            .renew()
            .await?
            .call(GuestOperation::Cancel(id), Vec::new(), limit)
            .await
    })
    .await
    .ok()?
    .ok()?;
    let outcome = decode_receipt(reply, id, guest.auth.boot_id)?;
    (!outcome_uncertain(&outcome)).then_some(outcome)
}

fn outcome_uncertain(outcome: &ActionOutcome) -> bool {
    matches!(
        outcome,
        ActionOutcome::Failed {
            error: ToolError {
                code: ToolErrorCode::OutcomeUnknown,
                ..
            }
        }
    )
}

fn decode_receipt(reply: BridgeReply, id: Uuid, boot: Uuid) -> Option<ActionOutcome> {
    let status = StatusCode::from_u16(reply.status_code).ok()?;
    if status.is_redirection() || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND)
    {
        return None;
    }
    let receipt: ActionReceipt = serde_json::from_value(reply.body).ok()?;
    (receipt.action_id == id && receipt.boot_id == boot).then_some(receipt.outcome)
}

fn action_result(outcome: ActionOutcome) -> Result<BrowserActionResponse, ToolError> {
    match outcome {
        ActionOutcome::Succeeded { response } => {
            if response
                .context_id
                .iter()
                .chain(&response.page_id)
                .any(|id| !safe_component(id))
            {
                return Err(invalid_receipt());
            }
            Ok(response)
        }
        ActionOutcome::Failed { error } => Err(error),
        ActionOutcome::NotFound => Err(Interrupted(ToolErrorCode::OutcomeUnknown).error()),
    }
}

fn record_error(response: &mut ToolCallResponse, error: ToolError) {
    response.status = match error.code {
        ToolErrorCode::Cancelled => ToolCallStatus::Cancelled,
        ToolErrorCode::Timeout => ToolCallStatus::TimedOut,
        ToolErrorCode::OutcomeUnknown => ToolCallStatus::Indeterminate,
        _ => ToolCallStatus::Failed,
    };
    response.error = Some(error);
}

fn session_expired() -> ToolError {
    tool_error(
        ToolErrorCode::SessionExpired,
        "browser context or tab needs to be recreated",
        false,
    )
}

fn invalid_receipt() -> ToolError {
    tool_error(
        ToolErrorCode::GuestError,
        "invalid browser action result",
        false,
    )
}

fn store_error(error: crate::store::StoreError) -> ToolError {
    GatewayError::from(error).tool_error()
}

fn validate_input(input: &RunBrowserInput, max_imports: usize) -> Result<(), GatewayError> {
    if !(1..=MAX_TIMEOUT_MS).contains(&input.timeout_ms) {
        return Err(GatewayError::Invalid("invalid browser action timeout"));
    }
    if input
        .context_id
        .iter()
        .chain(&input.page_id)
        .any(|id| !safe_component(id))
    {
        return Err(GatewayError::Invalid("invalid browser context or tab ID"));
    }
    if input.import_artifacts.len() > max_imports {
        return Err(GatewayError::Quota("browser artifact count exceeded"));
    }
    if let BrowserAction::Navigate { url } = &input.action
        && url != "about:blank"
        && url_origin(url).is_none()
    {
        return Err(GatewayError::Policy(
            "browser navigation requires HTTP or HTTPS without credentials",
        ));
    }
    if matches!(input.action, BrowserAction::CreateContext { .. })
        && (input.context_id.is_some() || input.page_id.is_some())
    {
        return Err(GatewayError::Invalid(
            "creating a browser context takes no context or tab ID",
        ));
    }
    Ok(())
}

pub(crate) fn url_origin(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
}

pub(crate) fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}
