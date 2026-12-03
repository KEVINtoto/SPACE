use std::time::Duration;

use agent_sandbox_protocol::{
    ComputerAction, FrameCaptureOptions, RunComputerInput, ToolCallResponse, ToolCallStatus,
    ToolError, ToolErrorCode,
    guest::{
        ComputerActionRequest, ComputerActionResponse, MAX_CLIPBOARD_BYTES,
        MIN_COMPUTER_INTERVAL_MS,
    },
    policy::{BusyPolicy, base64_size},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use serde_json::json;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    Gateway, GatewayError, SandboxRole, error::tool_error, state::response_for, store::CallRow,
    transport::GuestService,
};

use super::ui::{Interrupted, UiDispatch, record_error};

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

impl Gateway {
    pub(crate) async fn execute_computer(
        &self,
        row: &CallRow,
        input: RunComputerInput,
        cancel: &CancellationToken,
    ) -> Result<ToolCallResponse, GatewayError> {
        let start = Instant::now();
        let mut response = response_for(row);
        if let Err(error) = self
            .execute_computer_call(row, input, cancel, &mut response)
            .await
        {
            record_error(&mut response, error);
        }
        response.usage.wall_ms = start.elapsed().as_millis() as u64;
        Ok(response)
    }

    async fn execute_computer_call(
        &self,
        row: &CallRow,
        input: RunComputerInput,
        cancel: &CancellationToken,
        response: &mut ToolCallResponse,
    ) -> Result<(), ToolError> {
        let quotas = &self.0.config.quotas;
        let max_frames = input.max_frames.unwrap_or(5);
        let max_frame_bytes = quotas.max_frame_bytes.min(quotas.max_artifact_bytes);
        let mut request = ComputerActionRequest {
            action_id: Uuid::nil(),
            boot_id: Uuid::nil(),
            expected_frame_id: input.expected_frame_id,
            frame_fence: input.frame_fence,
            capture: input.capture,
            settle_timeout_ms: input.settle_timeout_ms.unwrap_or(1500),
            interval_ms: input.interval_ms.unwrap_or(150),
            max_frames,
            max_frame_bytes,
            timeout_ms: input.timeout_ms,
            action: input.action,
        };
        request
            .validate()
            .map_err(|message| GatewayError::Invalid(message).tool_error())?;
        let max_frames = if matches!(request.action, ComputerAction::Observe) {
            1
        } else {
            match request.capture {
                FrameCaptureOptions::PostActionSettled => 1,
                FrameCaptureOptions::Keyframes => max_frames as usize,
                FrameCaptureOptions::BeforeAndAfter => 2,
                FrameCaptureOptions::None => 0,
            }
        };
        if max_frames > quotas.max_artifacts {
            return Err(
                GatewayError::Quota("computer frame count exceeds the artifact quota").tool_error(),
            );
        }
        let cancelled = || Interrupted(ToolErrorCode::Cancelled).error();
        let lease = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(cancelled()),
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
                () = cancel.cancelled() => return Err(cancelled()),
                lock = lease.gate.ui.lock() => lock,
            },
        };
        let guest = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(cancelled()),
            result = self.prepare_guest(&lease.sandbox, GuestService::Computer, &mut ui) => result.map_err(|error| error.tool_error())?,
        };
        self.recover_ui_gate(row, &guest, &mut ui).await?;
        // Keyboard and mouse input can navigate the same Chromium that browserd owns.
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(cancelled()),
            result = self.prepare_browser(&lease.sandbox, lease.role, &mut ui) => {
                result.map_err(|error| error.tool_error())?;
            }
        }
        if let Some(next) = ui.next_computer_action {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(cancelled()),
                () = sleep_until(next) => {},
            }
        }
        request.action_id = Uuid::now_v7();
        request.boot_id = guest.auth.boot_id;
        response.usage.input_bytes = serde_json::to_vec(&request.action)
            .map_err(|_| GatewayError::Internal.tool_error())?
            .len() as u64;
        if cancel.is_cancelled()
            || !self
                .0
                .store
                .dispatch(&row.call_id, &lease.sandbox, None)
                .await
                .map_err(|error| GatewayError::from(error).tool_error())?
        {
            return Err(cancelled());
        }

        let dispatch = UiDispatch {
            gateway: self,
            row,
            guest: &guest,
            deadline: Instant::now() + Duration::from_millis(request.timeout_ms),
            cancel,
        };
        let result = dispatch.send(request.action_id, &request).await;
        ui.next_computer_action =
            Some(Instant::now() + Duration::from_millis(MIN_COMPUTER_INTERVAL_MS));
        let ComputerActionResponse { result, frames } = result?;
        drop(ui);

        if frames.len() > max_frames || result.frame_id != frames.last().map(|frame| frame.frame_id)
        {
            return Err(invalid_frames());
        }
        if let Some(clipboard) = &result.clipboard {
            if !matches!(request.action, ComputerAction::ClipboardRead)
                || clipboard.len() > MAX_CLIPBOARD_BYTES
            {
                return Err(tool_error(
                    ToolErrorCode::GuestError,
                    "invalid computer clipboard result",
                    false,
                ));
            }
            response.usage.output_bytes += clipboard.len() as u64;
        }
        let mut remaining = quotas.max_artifact_bytes;
        let mut frame_results = Vec::with_capacity(frames.len());
        let mut decoded = Vec::with_capacity(frames.len());
        for frame in frames {
            base64_size(&frame.data_base64, max_frame_bytes.min(remaining)).map_err(|_| {
                GatewayError::Quota("computer screenshot exceeds the artifact quota").tool_error()
            })?;
            let data = STANDARD
                .decode(&frame.data_base64)
                .map_err(|_| invalid_frames())?;
            if !data.starts_with(PNG_SIGNATURE) || data.len() > remaining.min(max_frame_bytes) {
                return Err(invalid_frames());
            }
            remaining -= data.len();
            decoded.push((frame, data));
        }
        for (frame, data) in decoded {
            response.usage.output_bytes += data.len() as u64;
            let artifact = self
                .0
                .artifacts
                .put(self.tenant(), Bytes::from(data), "screenshot.png")
                .await
                .map_err(|error| GatewayError::from(error).tool_error())?;
            frame_results.push(json!({
                "frame_id": frame.frame_id, "width": frame.width, "height": frame.height,
                "active_window": frame.active_window, "artifact_id": artifact.artifact_id,
            }));
            response.artifacts.push(artifact);
        }
        response.result = json!({
            "frame_id": result.frame_id,
            "settled": result.settled,
            "diff_ratio": result.diff_ratio,
            "changed_bbox": result.changed_bbox,
            "clipboard": result.clipboard,
            "frames": frame_results,
        });
        response.usage.sandbox_snapshot = self.sample_sandbox(&lease.sandbox).await;
        response.status = ToolCallStatus::Succeeded;
        Ok(())
    }
}

fn invalid_frames() -> ToolError {
    tool_error(
        ToolErrorCode::GuestError,
        "invalid computer screenshot result",
        false,
    )
}
