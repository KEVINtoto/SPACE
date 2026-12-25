use agent_sandbox_protocol::{FrameCaptureOptions, guest::ActiveWindow};
use uuid::Uuid;

use super::*;

fn frame(target: bool, remote: bool, window: u32) -> Snapshot {
    let width = 200;
    let height = 160;
    let mut rgb = vec![0; width * height * 3];
    for y in 0..40 {
        for x in 0..40 {
            if target {
                rgb[(y * width + x) * 3] = 255;
            }
            if remote {
                rgb[((y + 100) * width + x + 150) * 3] = 255;
            }
        }
    }
    Snapshot::new(RawFrame {
        width: width as u32,
        height: height as u32,
        rgb,
        active: Some(ActiveWindow {
            id: window,
            title: "Synthetic window".to_owned(),
            bounds: FrameBounds {
                x: 0,
                y: 0,
                width: 200,
                height: 160,
            },
        }),
    })
}

#[test]
fn fence_checks_generation_history_focus_and_target_before_input() {
    let mut history = History::new(71);
    let baseline = history.insert(frame(false, false, 12));
    let mut request = ComputerActionRequest {
        action_id: Uuid::nil(),
        boot_id: Uuid::nil(),
        expected_frame_id: None,
        frame_fence: FrameFenceMode::Smart,
        capture: FrameCaptureOptions::None,
        settle_timeout_ms: 1500,
        interval_ms: 150,
        max_frames: 5,
        max_frame_bytes: 4096,
        timeout_ms: 1000,
        action: ComputerAction::Click {
            x: 20,
            y: 20,
            button: Default::default(),
        },
    };
    let same = frame(false, false, 12);
    assert_eq!(history.check(&request, &same), Err("missing_baseline"));
    request.expected_frame_id = Some(FrameToken {
        boot_epoch: 70,
        seq: baseline.seq,
    });
    assert_eq!(history.check(&request, &same), Err("generation_mismatch"));
    request.expected_frame_id = Some(baseline);
    assert_eq!(history.check(&request, &frame(false, true, 12)), Ok(()));
    assert_eq!(
        history.check(&request, &frame(true, false, 12)),
        Err("target_changed")
    );
    assert_eq!(
        history.check(&request, &frame(false, false, 13)),
        Err("active_window_changed")
    );
    request.frame_fence = FrameFenceMode::Strict;
    assert_eq!(
        history.check(&request, &frame(false, true, 12)),
        Err("pixels_changed")
    );
    for _ in 0..HISTORY_FRAMES {
        history.insert(frame(false, false, 12));
    }
    assert_eq!(history.check(&request, &same), Err("frame_evicted"));
    request.frame_fence = FrameFenceMode::None;
    assert_eq!(history.check(&request, &same), Ok(()));
}

#[test]
fn raw_png_matches_legacy_encoding() {
    let snapshot = frame(false, false, 1);
    let raw = &snapshot.frame;
    let png = raw.encode_png(4 * 1024 * 1024).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(raw.encode_png(png.len()).unwrap(), png);
    assert!(raw.encode_png(png.len() - 1).is_err());
}