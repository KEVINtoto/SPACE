use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{from_value, json, to_value};

use crate::{
    FrameToken, RunBrowserInput, RunCodeInput, RunComputerInput, ToolCallResponse,
    computer::{ComputerAction, FrameCaptureOptions, FrameFenceMode},
    policy::{self, BatchSizeError, MAX_BATCH_BYTES, MAX_FILE_BYTES},
    tools::{CodeInputError, CodeInputFile, DEFAULT_CWD},
};

#[test]
fn code_defaults_and_byte_limits_match_the_file_contract() {
    let mut code: RunCodeInput = from_value(json!({
        "session_id": "ses_test", "language": "python", "code": "print(1)"
    }))
    .unwrap();
    assert_eq!(code.cwd, DEFAULT_CWD);
    assert_eq!(code.timeout_ms, 30_000);
    code.files = vec![CodeInputFile {
        path: "x".into(),
        data_base64: STANDARD.encode(vec![0; MAX_BATCH_BYTES - 1]),
    }];
    assert!(code.validate().is_ok());
    code.files[0].path.push('y');
    assert_eq!(
        code.validate(),
        Err(CodeInputError::Files(BatchSizeError::TooLarge))
    );
    code.files[0].data_base64 = "A===".into();
    assert_eq!(
        code.validate(),
        Err(CodeInputError::Files(BatchSizeError::InvalidBase64))
    );
    assert!(policy::base64_size("YQ", 16).is_err());
    code.code = "é".repeat(MAX_FILE_BYTES / 2 + 1);
    assert_eq!(code.validate(), Err(CodeInputError::CodeTooLarge));
    assert!(
        from_value::<RunCodeInput>(json!({
            "session_id": "ses_test", "language": "shell", "code": "", "timeout_ms": 120_001
        }))
        .is_err()
    );
}

#[test]
fn browser_and_computer_actions_use_the_flat_tool_wire_format() {
    let browser: RunBrowserInput = from_value(json!({
        "session_id": "ses_test", "action": "type", "selector": "#name",
        "text": "上海", "mode": "insert_text", "submit": true
    }))
    .unwrap();
    let browser = to_value(browser).unwrap();
    assert_eq!(browser["action"], "type");
    assert_eq!(browser["clear_first"], false);
    assert_eq!(browser["timeout_ms"], 30_000);

    let input: RunComputerInput = from_value(json!({
        "session_id": "ses_test", "action": "click", "x": 5, "y": 20,
        "expected_frame_id": "frm_381_42"
    }))
    .unwrap();
    assert_eq!(
        input.expected_frame_id,
        Some(FrameToken {
            boot_epoch: 381,
            seq: 42
        })
    );
    assert_eq!(input.capture, FrameCaptureOptions::PostActionSettled);
    assert_eq!(input.frame_fence, FrameFenceMode::Smart);
    assert!(matches!(input.action, ComputerAction::Click { .. }));
    assert_eq!(to_value(input).unwrap()["expected_frame_id"], "frm_381_42");
    for malformed in [
        "42",
        "frm_1_-1",
        "frm_1_2_3",
        "frm_01_2",
        "frm_18446744073709551616_0",
    ] {
        assert!(malformed.parse::<FrameToken>().is_err(), "{malformed}");
    }
}

#[test]
fn result_envelope_preserves_absent_sandbox_and_redacted_replay() {
    let response: ToolCallResponse = from_value(json!({
        "call_id": "tc_test", "session_id": "ses_test", "workspace_id": "ws_test",
        "sandbox_id": null, "status": "failed", "result": null, "artifacts": [],
        "warnings": [], "error": { "code": "SANDBOX_UNAVAILABLE", "message": "unavailable",
            "retryable": true, "details": null },
        "usage": { "wall_ms": 50, "input_bytes": 8, "output_bytes": 0, "sandbox_snapshot": null }
    }))
    .unwrap();
    assert!(!response.redacted_on_replay);
    let wire = to_value(response).unwrap();
    assert_eq!(wire.get("sandbox_id"), Some(&json!(null)));
    assert_eq!(wire["error"]["code"], "SANDBOX_UNAVAILABLE");
    assert_eq!(wire["usage"]["sandbox_snapshot"], json!(null));
}
