use crate::frame::FrameToken;

use super::*;

#[test]
fn tool_call_id_round_trip() {
    let id = ToolCallId::generate();
    assert_eq!(id.as_uuid().get_version_num(), 7);
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(serde_json::from_str::<ToolCallId>(&json).unwrap(), id);
}

#[test]
fn action_id_round_trip() {
    let id = ActionId::generate();
    assert_eq!(id.as_uuid().get_version_num(), 7);
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(serde_json::from_str::<ActionId>(&json).unwrap(), id);
}

#[test]
fn generation_is_a_number() {
    let generation = DesktopGeneration::new(12);
    assert_eq!(serde_json::to_string(&generation).unwrap(), "12");
    let back: DesktopGeneration = serde_json::from_str("12").unwrap();
    assert_eq!(back.get(), 12);
    assert!(serde_json::from_str::<DesktopGeneration>("-1").is_err())
}

#[test]
fn frame_round_trip() {
    let frame = FrameToken {
        boot_epoch: 42,
        seq: 7,
    };
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(json, r#""frame_42_7""#);
    assert_eq!(serde_json::from_str::<FrameToken>(&json).unwrap(), frame);
}

#[test]
fn frame_rejects_bad_input() {
    for bad in ["42_7", "frm_42_7", "frame_042_7", "frame_1_", "frame_1_2_3"] {
        assert!(bad.parse::<FrameToken>().is_err(), "{bad}");
    }
}
