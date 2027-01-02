use std::{collections::VecDeque, sync::Arc};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use sha2::{Digest, Sha256};

pub(crate) use pplx_space_spaced_guest_ui_model::{
    ActiveWindow, ComputerAction, ComputerActionRequest, ComputerFrame, FrameBounds,
    FrameFenceMode, FrameToken, Point, ToolError, ToolErrorCode,
};

use crate::{error, guest_error};

const THUMB_WIDTH: u32 = 160;
const THUMB_HEIGHT: u32 = 100;
const HISTORY_FRAMES: usize = 16;
const HISTORY_BYTES: usize = 48 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub active: Option<ActiveWindow>,
}

impl RawFrame {
    fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let index = ((y * self.width + x) * 3) as usize;
        self.rgb
            .get(index..index + 3)
            .and_then(|pixel| pixel.try_into().ok())
            .expect("RGB pixel")
    }

    fn focus(&self) -> Option<(u32, FrameBounds)> {
        self.active
            .as_ref()
            .map(|window| (window.id, window.bounds))
    }

    fn thumb(&self) -> Vec<[u8; 3]> {
        (0..THUMB_HEIGHT)
            .flat_map(|y| {
                (0..THUMB_WIDTH).map(move |x| {
                    self.pixel(x * self.width / THUMB_WIDTH, y * self.height / THUMB_HEIGHT)
                })
            })
            .collect()
    }

    fn same_size(&self, other: &Self) -> bool {
        (self.width, self.height) == (other.width, other.height)
    }

    pub fn diff(&self, other: &Self) -> (f64, Option<FrameBounds>) {
        if !self.same_size(other) {
            return (
                1.0,
                Some(FrameBounds {
                    x: 0,
                    y: 0,
                    width: other.width,
                    height: other.height,
                }),
            );
        }
        let mut changed = 0;
        let (mut left, mut top, mut right, mut bottom) = (self.width, self.height, 0, 0);
        for y in 0..self.height {
            for x in 0..self.width {
                if self.pixel(x, y) != other.pixel(x, y) {
                    changed += 1;
                    left = left.min(x);
                    right = right.max(x);
                    top = top.min(y);
                    bottom = bottom.max(y);
                }
            }
        }
        let bounds = (changed != 0).then(|| FrameBounds {
            x: left as i32,
            y: top as i32,
            width: right - left + 1,
            height: bottom - top + 1,
        });
        (ratio(changed, (self.width * self.height) as usize), bounds)
    }

    pub fn encode_png(&self, limit: usize) -> Result<Vec<u8>, ToolError> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder
            .write_header()
            .map_err(guest_error)?
            .write_image_data(&self.rgb)
            .map_err(guest_error)?;
        if png.len() > limit {
            return Err(error(
                ToolErrorCode::QuotaExceeded,
                "screenshot exceeds the frame byte limit",
            ));
        }
        Ok(png)
    }

    pub fn encode(
        &self,
        id: FrameToken,
        limit: usize,
    ) -> Result<(ComputerFrame, usize), ToolError> {
        let png = self.encode_png(limit)?;
        let size = png.len();
        Ok((
            ComputerFrame {
                frame_id: id,
                width: self.width,
                height: self.height,
                active_window: self.active.clone(),
                data_base64: STANDARD.encode(png),
            },
            size,
        ))
    }
}

pub(crate) struct Snapshot {
    pub frame: Arc<RawFrame>,
    hash: [u8; 32],
    thumb: Vec<[u8; 3]>,
}

impl Snapshot {
    pub fn new(frame: RawFrame) -> Self {
        Self {
            hash: Sha256::digest(&frame.rgb).into(),
            thumb: frame.thumb(),
            frame: Arc::new(frame),
        }
    }

    pub fn difference(&self, other: &Self) -> f64 {
        if !self.frame.same_size(&other.frame) || self.frame.focus() != other.frame.focus() {
            return 1.0;
        }
        let changed = self
            .thumb
            .iter()
            .zip(&other.thumb)
            .filter(|(a, b)| pixel_changed(**a, **b))
            .count();
        ratio(changed, self.thumb.len())
    }

    fn roi_difference(&self, other: &Self, point: Point) -> f64 {
        let frame = &self.frame;
        let left = point.x.saturating_sub(48);
        let top = point.y.saturating_sub(48);
        let right = (point.x + 48).min(frame.width);
        let bottom = (point.y + 48).min(frame.height);
        let mut changed = 0;
        for y in top..bottom {
            for x in left..right {
                changed += usize::from(pixel_changed(frame.pixel(x, y), other.frame.pixel(x, y)));
            }
        }
        ratio(changed, ((right - left) * (bottom - top)) as usize)
    }
}

fn pixel_changed(left: [u8; 3], right: [u8; 3]) -> bool {
    left.into_iter().zip(right).any(|(a, b)| a.abs_diff(b) > 8)
}

fn ratio(changed: usize, total: usize) -> f64 {
    changed as f64 / total as f64
}

pub(crate) struct History {
    epoch: u64,
    seq: u64,
    bytes: usize,
    frames: VecDeque<(FrameToken, Snapshot)>,
}

impl History {
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            seq: 0,
            bytes: 0,
            frames: VecDeque::new(),
        }
    }

    pub fn insert(&mut self, frame: Snapshot) -> FrameToken {
        self.seq += 1;
        let id = FrameToken {
            boot_epoch: self.epoch,
            seq: self.seq,
        };
        let size = frame.frame.rgb.len();
        while self.frames.len() >= HISTORY_FRAMES || self.bytes + size > HISTORY_BYTES {
            let Some((_, oldest)) = self.frames.pop_front() else {
                break;
            };
            self.bytes -= oldest.frame.rgb.len();
        }
        self.bytes += size;
        self.frames.push_back((id, frame));
        id
    }

    pub fn check(
        &self,
        request: &ComputerActionRequest,
        current: &Snapshot,
    ) -> Result<(), &'static str> {
        let fence = request.frame_fence;
        if fence == FrameFenceMode::None || !request.action.requires_frame_baseline() {
            return Ok(());
        }
        let id = request.expected_frame_id.ok_or("missing_baseline")?;
        if id.boot_epoch != self.epoch {
            return Err("generation_mismatch");
        }
        let (_, baseline) = self
            .frames
            .iter()
            .find(|(token, _)| *token == id)
            .ok_or("frame_evicted")?;
        if !baseline.frame.same_size(&current.frame) {
            return Err("screen_changed");
        }
        if baseline.frame.focus() != current.frame.focus() {
            return Err("active_window_changed");
        }
        if fence == FrameFenceMode::Strict {
            return if baseline.hash == current.hash {
                Ok(())
            } else {
                Err("pixels_changed")
            };
        }
        if target_points(&request.action)
            .into_iter()
            .flatten()
            .any(|point| {
                point.x < current.frame.width
                    && point.y < current.frame.height
                    && baseline.roi_difference(current, point) > 0.05
            })
        {
            return Err("target_changed");
        }
        if baseline.difference(current) > 0.25 {
            return Err("layout_changed");
        }
        Ok(())
    }
}

pub(crate) fn target_points(action: &ComputerAction) -> [Option<Point>; 2] {
    match action {
        ComputerAction::Move { x, y }
        | ComputerAction::Click { x, y, .. }
        | ComputerAction::DoubleClick { x, y, .. }
        | ComputerAction::Scroll { x, y, .. } => [Some(Point { x: *x, y: *y }), None],
        ComputerAction::Drag { from, to, .. } => [Some(*from), Some(*to)],
        _ => [None, None],
    }
}

pub(crate) fn stale(reason: &str, id: FrameToken) -> ToolError {
    ToolError {
        code: ToolErrorCode::StaleFrame,
        message: "desktop changed or its frame baseline is unavailable".to_owned(),
        retryable: true,
        details: json!({"reason": reason, "current_frame_id": id}),
    }
}

#[cfg(test)]
mod tests;
