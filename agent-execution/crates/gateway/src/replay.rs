use std::{sync::Arc, time::Duration};

use agent_sandbox_protocol::{
    ArtifactRef, FrameToken, ProcessOutcome, RunCodeResult, ToolCallResponse, ToolCallStatus,
    ToolErrorCode, ToolUsage, tools::OutputTruncationReason,
};
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ConfigError,
    error::{redacted_message, tool_error},
    store::CallRow,
    tools::{safe_component, url_origin},
};

#[derive(Clone)]
pub struct ReplayOptions {
    key: Arc<LessSafeKey>,
    ttl: Duration,
}

impl ReplayOptions {
    pub fn new(key: [u8; 32], ttl: Duration) -> Result<Self, ConfigError> {
        if ttl.is_zero() || ttl.as_secs() > 365 * 24 * 3600 {
            return Err(ConfigError::Invalid("GATEWAY_REPLAY_TTL_SECONDS"));
        }
        let key = UnboundKey::new(&AES_256_GCM, &key)
            .map_err(|_| ConfigError::Invalid("GATEWAY_REPLAY_KEY"))?;
        Ok(Self {
            key: Arc::new(LessSafeKey::new(key)),
            ttl,
        })
    }

    pub(crate) fn seal(&self, response: &ToolCallResponse) -> Option<(Vec<u8>, i64)> {
        let mut payload = serde_json::to_vec(response).ok()?;
        let mut nonce = [0; NONCE_LEN];
        getrandom::fill(&mut nonce).ok()?;
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(response.call_id.as_bytes()),
                &mut payload,
            )
            .ok()?;
        let mut encrypted = nonce.to_vec();
        encrypted.extend(payload);
        let seconds = i64::try_from(self.ttl.as_secs().max(1)).ok()?;
        let expires = jiff::Timestamp::now().as_second().saturating_add(seconds);
        Some((encrypted, expires))
    }

    pub(crate) fn open(&self, record: &CallRow) -> Option<ToolCallResponse> {
        let expires = record.encrypted_expires_at?;
        if expires <= jiff::Timestamp::now().as_second() {
            return None;
        }
        let mut payload = record.encrypted_payload.as_ref()?.clone();
        let (nonce, data) = payload.split_at_mut_checked(NONCE_LEN)?;
        let plain = self
            .key
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).ok()?,
                Aad::from(record.call_id.as_bytes()),
                data,
            )
            .ok()?;
        serde_json::from_slice(plain).ok()
    }
}

/// Persist only result fields whose confidentiality contract is known.
#[derive(Serialize, Deserialize)]
pub(crate) struct ReplayRecord {
    status: ToolCallStatus,
    code: Option<CodeReplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser: Option<BrowserReplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    computer_frame: Option<FrameToken>,
    artifacts: Vec<ArtifactRef>,
    error: Option<(ToolErrorCode, bool)>,
    usage: ToolUsage,
}

#[derive(Serialize, Deserialize)]
struct CodeReplay {
    outcome: ProcessOutcome,
    exit_code: Option<i32>,
    truncation_reason: Option<OutputTruncationReason>,
}

#[derive(Serialize, Deserialize)]
struct BrowserReplay {
    context_id: Option<String>,
    page_id: Option<String>,
    url_origin: Option<String>,
}

impl ReplayRecord {
    pub(crate) fn from_response(response: &ToolCallResponse) -> Self {
        let code = RunCodeResult::deserialize(&response.result)
            .ok()
            .map(|result| CodeReplay {
                outcome: result.outcome,
                exit_code: result.exit_code,
                truncation_reason: result.truncation_reason,
            });
        let get = |key: &str| response.result.get(key).and_then(Value::as_str);
        let browser = (response.result.get("context_id").is_some()
            && response.result.get("page_id").is_some())
        .then(|| BrowserReplay {
            context_id: get("context_id")
                .filter(|value| safe_component(value))
                .map(str::to_owned),
            page_id: get("page_id")
                .filter(|value| safe_component(value))
                .map(str::to_owned),
            url_origin: get("url_origin").and_then(url_origin),
        });
        Self {
            status: response.status,
            code,
            browser,
            computer_frame: get("frame_id").and_then(|value| value.parse().ok()),
            artifacts: response.artifacts.clone(),
            error: response
                .error
                .as_ref()
                .map(|error| (error.code, error.retryable)),
            usage: response.usage.clone(),
        }
    }

    pub(crate) fn into_response(self, row: CallRow) -> ToolCallResponse {
        let result = if let Some(browser) = self.browser {
            json!(browser)
        } else if let Some(frame_id) = self.computer_frame {
            json!({"frame_id": frame_id})
        } else if let Some(code) = self.code {
            serde_json::to_value(RunCodeResult {
                outcome: code.outcome,
                exit_code: code.exit_code,
                stdout: String::new(),
                stderr: String::new(),
                output_complete: false,
                truncation_reason: code.truncation_reason,
            })
            .expect("code result is serializable")
        } else {
            Value::Null
        };
        ToolCallResponse {
            call_id: row.call_id,
            session_id: row.session_id,
            workspace_id: row.workspace_id,
            sandbox_id: row.sandbox_id,
            status: self.status,
            result,
            artifacts: self.artifacts,
            warnings: Vec::new(),
            redacted_on_replay: true,
            error: self
                .error
                .map(|(code, retryable)| tool_error(code, redacted_message(code), retryable)),
            usage: self.usage,
        }
    }
}
