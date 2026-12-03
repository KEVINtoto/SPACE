use std::time::Duration;

use agent_sandbox_protocol::{
    ToolCallResponse, ToolCallStatus, ToolError, ToolErrorCode,
    guest::{ActionOutcome, ActionReceipt, BridgeReply},
};
use http::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    Gateway, GatewayError,
    error::tool_error,
    state::response_for,
    store::CallRow,
    transport::{GuestConnection, GuestOperation, GuestWorkspace},
};

#[derive(Debug)]
pub(super) struct Interrupted(pub ToolErrorCode);

impl Interrupted {
    pub fn error(&self) -> ToolError {
        match self.0 {
            ToolErrorCode::Cancelled => tool_error(self.0, "UI call cancelled", false),
            ToolErrorCode::Timeout => tool_error(self.0, "UI call deadline elapsed", false),
            _ => tool_error(self.0, "UI action outcome could not be confirmed", false),
        }
    }
}

pub(crate) fn interrupted_ui_call(row: &CallRow) -> ToolCallResponse {
    let mut response = response_for(row);
    record_error(
        &mut response,
        Interrupted(ToolErrorCode::OutcomeUnknown).error(),
    );
    response
}

impl Gateway {
    pub(super) async fn recover_ui_gate(
        &self,
        row: &CallRow,
        guest: &GuestConnection,
        workspace: &mut GuestWorkspace,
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
        let service = pending.service();
        let id = pending.action_id().map_err(store_error)?;
        if pending.sandbox_id == guest.sandbox {
            let original = if service == guest.service {
                guest.clone()
            } else {
                self.prepare_guest(&guest.sandbox, service, workspace)
                    .await
                    .map_err(|error| error.tool_error())?
            };
            if pending.boot_id().map_err(store_error)? == original.auth.boot_id
                && confirm_cancel::<Value>(&original, id, self.0.config.process_control_timeout)
                    .await
                    .is_none()
            {
                return Err(tool_error(
                    ToolErrorCode::SandboxUnavailable,
                    "previous UI action is awaiting guest recovery",
                    true,
                ));
            }
        }
        self.0
            .store
            .clear_ui_action(&row.workspace_id, service, id)
            .await
            .map_err(store_error)
    }
}

pub(super) struct UiDispatch<'a> {
    pub gateway: &'a Gateway,
    pub row: &'a CallRow,
    pub guest: &'a GuestConnection,
    pub deadline: Instant,
    pub cancel: &'a CancellationToken,
}

impl UiDispatch<'_> {
    pub(super) async fn send<T: DeserializeOwned>(
        &self,
        action_id: Uuid,
        request: &impl Serialize,
    ) -> Result<T, ToolError> {
        if self.cancel.is_cancelled() {
            return Err(Interrupted(ToolErrorCode::Cancelled).error());
        }
        let allowance = self.deadline.saturating_duration_since(Instant::now());
        if allowance.is_zero() {
            return Err(Interrupted(ToolErrorCode::Timeout).error());
        }
        let body = serde_json::to_vec(request).map_err(|_| GatewayError::Internal.tool_error())?;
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
                self.guest.service,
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
                    .clear_ui_action(&self.row.workspace_id, guest.service, action_id)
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
            .clear_ui_action(&self.row.workspace_id, guest.service, action_id)
            .await
            .map_err(store_error)?;
        action_result(outcome)
    }
}

async fn confirm_cancel<T: DeserializeOwned>(
    guest: &GuestConnection,
    id: Uuid,
    limit: Duration,
) -> Option<ActionOutcome<T>> {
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

fn outcome_uncertain<T>(outcome: &ActionOutcome<T>) -> bool {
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

fn decode_receipt<T: DeserializeOwned>(
    reply: BridgeReply,
    id: Uuid,
    boot: Uuid,
) -> Option<ActionOutcome<T>> {
    let status = StatusCode::from_u16(reply.status_code).ok()?;
    if status.is_redirection() || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND)
    {
        return None;
    }
    let receipt: ActionReceipt<T> = serde_json::from_value(reply.body).ok()?;
    (receipt.action_id == id && receipt.boot_id == boot).then_some(receipt.outcome)
}

fn action_result<T>(outcome: ActionOutcome<T>) -> Result<T, ToolError> {
    match outcome {
        ActionOutcome::Succeeded { response } => Ok(response),
        ActionOutcome::Failed { error } => Err(error),
        ActionOutcome::NotFound => Err(Interrupted(ToolErrorCode::OutcomeUnknown).error()),
    }
}

pub(super) fn record_error(response: &mut ToolCallResponse, error: ToolError) {
    response.status = match error.code {
        ToolErrorCode::Cancelled => ToolCallStatus::Cancelled,
        ToolErrorCode::Timeout => ToolCallStatus::TimedOut,
        ToolErrorCode::OutcomeUnknown => ToolCallStatus::Indeterminate,
        _ => ToolCallStatus::Failed,
    };
    response.error = Some(error);
}

fn store_error(error: crate::store::StoreError) -> ToolError {
    GatewayError::from(error).tool_error()
}
