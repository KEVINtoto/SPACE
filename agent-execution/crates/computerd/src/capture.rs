use std::{
    thread,
    time::{Duration, Instant},
};

use agent_sandbox_protocol::{
    ComputerAction, FrameCaptureOptions, FrameFenceMode, ToolError, ToolErrorCode,
    guest::{BRIDGE_MAX_BYTES, ComputerActionRequest, ComputerActionResponse, ComputerResult},
};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::{error, invalid},
    frame::{History, Snapshot, stale, target_points},
    x11::Desktop,
};

const SETTLE_INTERVAL: Duration = Duration::from_millis(150);
// Account for base64 expansion and the bounded JSON envelope.
const RESPONSE_PNG_BYTES: usize = 11 * 1024 * 1024;

pub(crate) struct Operation<'a> {
    cancel: CancellationToken,
    deadline: Instant,
    request: &'a ComputerActionRequest,
    next_sample: Instant,
    samples: Vec<Snapshot>,
}

impl<'a> Operation<'a> {
    pub(crate) fn new(
        request: &'a ComputerActionRequest,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Self {
        Self {
            request,
            cancel,
            deadline,
            next_sample: Instant::now(),
            samples: Vec::new(),
        }
    }

    pub(crate) fn check(&self) -> Result<(), ToolError> {
        if self.deadline <= Instant::now() {
            return Err(error(
                ToolErrorCode::Timeout,
                "computer action exceeded its deadline",
            ));
        }
        if self.cancel.is_cancelled() {
            return Err(error(
                ToolErrorCode::Cancelled,
                "computer action was cancelled",
            ));
        }
        Ok(())
    }

    pub(crate) fn wait(
        &mut self,
        desktop: &mut Desktop,
        duration: Duration,
    ) -> Result<(), ToolError> {
        let end = Instant::now() + duration;
        loop {
            self.check()?;
            desktop.pump_events()?;
            if self.request.capture == FrameCaptureOptions::Keyframes
                && !matches!(self.request.action, ComputerAction::Observe)
                && Instant::now() >= self.next_sample
                && self.samples.len() + 1 < self.request.max_frames as usize
            {
                self.next_sample = Instant::now() + Duration::from_millis(self.request.interval_ms);
                let frame = Snapshot::new(desktop.capture_raw()?);
                self.add_sample(frame);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return self.check();
            }
            thread::sleep(left.min(Duration::from_millis(10)));
        }
    }

    fn add_sample(&mut self, frame: Snapshot) {
        let bytes: usize = self
            .samples
            .iter()
            .map(|sample| sample.frame.rgb.len())
            .sum();
        if bytes + frame.frame.rgb.len() <= 48 * 1024 * 1024
            && self
                .samples
                .last()
                .is_none_or(|last| last.difference(&frame) >= 0.01)
        {
            self.samples.push(frame);
        }
    }

    pub(crate) fn run(
        mut self,
        desktop: &mut Desktop,
        history: &mut History,
    ) -> Result<ComputerActionResponse, ToolError> {
        let request = self.request;
        let mut result = ComputerResult::default();
        self.check()?;
        if matches!(request.action, ComputerAction::Observe) {
            self.samples.push(Snapshot::new(desktop.capture_raw()?));
            return self.encode(result, history);
        }
        let needs_baseline =
            request.frame_fence != FrameFenceMode::None && request.action.requires_frame_baseline();
        let needs_before = matches!(
            request.capture,
            FrameCaptureOptions::BeforeAndAfter | FrameCaptureOptions::Keyframes
        );
        let before = if needs_baseline || needs_before {
            let live = Snapshot::new(desktop.capture_raw()?);
            if let Err(reason) = history.check(request, &live) {
                return Err(stale(reason, history.insert(live)));
            }
            validate_points(&request.action, live.frame.width, live.frame.height)?;
            Some(live)
        } else {
            let (width, height) = desktop.screen_size()?;
            validate_points(&request.action, width, height)?;
            None
        };
        let before = match request.capture {
            FrameCaptureOptions::Keyframes => {
                if request.max_frames > 1 {
                    self.add_sample(before.expect("keyframe baseline"));
                }
                self.next_sample = Instant::now() + Duration::from_millis(request.interval_ms);
                None
            }
            FrameCaptureOptions::BeforeAndAfter => before,
            _ => None,
        };

        self.check()?;
        result.clipboard = desktop.apply(&request.action, &mut self)?;
        match request.capture {
            FrameCaptureOptions::None => (),
            FrameCaptureOptions::Keyframes => {
                self.check()?;
                let after = Snapshot::new(desktop.capture_raw()?);
                // Keep the final screenshot even when it duplicates the last sample.
                if self
                    .samples
                    .last()
                    .is_some_and(|last| last.difference(&after) < 0.01)
                {
                    self.samples.pop();
                }
                self.samples.push(after);
            }
            FrameCaptureOptions::BeforeAndAfter | FrameCaptureOptions::PostActionSettled => {
                let (after, settled) = self.settled(desktop)?;
                result.settled = Some(settled);
                if let Some(before) = before {
                    let (ratio, bounds) = before.frame.diff(&after.frame);
                    result.diff_ratio = Some(ratio);
                    result.changed_bbox = bounds;
                    self.samples.push(before);
                }
                self.samples.push(after);
            }
        }
        self.encode(result, history)
    }

    fn settled(&mut self, desktop: &mut Desktop) -> Result<(Snapshot, bool), ToolError> {
        let end = Instant::now() + Duration::from_millis(self.request.settle_timeout_ms);
        let mut previous: Option<Snapshot> = None;
        loop {
            self.wait(
                desktop,
                SETTLE_INTERVAL.min(end.saturating_duration_since(Instant::now())),
            )?;
            let frame = Snapshot::new(desktop.capture_raw()?);
            if previous
                .as_ref()
                .is_some_and(|last| last.difference(&frame) < 0.01)
            {
                return Ok((frame, true));
            }
            if Instant::now() >= end {
                return Ok((frame, false));
            }
            previous = Some(frame);
        }
    }

    fn encode(
        mut self,
        mut result: ComputerResult,
        history: &mut History,
    ) -> Result<ComputerActionResponse, ToolError> {
        let result_bytes = serde_json::to_vec(&result)
            .map_err(crate::backend::guest_error)?
            .len();
        // Reserve space for frame metadata and the bridge envelope before
        // converting the remaining base64 capacity to decoded bytes.
        let remaining_wire = BRIDGE_MAX_BYTES.saturating_sub(result_bytes + 64 * 1024);
        let mut remaining = RESPONSE_PNG_BYTES.min(remaining_wire / 4 * 3);
        let mut frames = Vec::with_capacity(self.samples.len());
        for snapshot in std::mem::take(&mut self.samples) {
            self.check()?;
            let frame = snapshot.frame.clone();
            let id = history.insert(snapshot);
            let (encoded, size) = frame.encode(id, remaining.min(self.request.max_frame_bytes))?;
            remaining -= size;
            result.frame_id = Some(id);
            frames.push(encoded);
        }
        Ok(ComputerActionResponse { result, frames })
    }
}

fn validate_points(action: &ComputerAction, width: u32, height: u32) -> Result<(), ToolError> {
    if target_points(action)
        .into_iter()
        .flatten()
        .any(|p| p.x >= width || p.y >= height)
    {
        return Err(invalid("pointer coordinates lie outside the desktop"));
    }
    Ok(())
}
