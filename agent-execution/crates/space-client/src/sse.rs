//! Command SSE framing and bounded output recovery.

use std::{pin::Pin, time::Duration};

use agent_sandbox_protocol::tools::OutputTruncationReason;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout};

use crate::{
    Error, SpaceClient,
    error::{ApiFailure, ErrorDetail},
    models::{Command, ProcessExitStatus, ProcessState},
};

const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
const REATTACH_DELAY: Duration = Duration::from_millis(100);

pub type CommandEventStream = Pin<Box<dyn Stream<Item = Result<CommandEvent, Error>> + Send>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandEvent {
    /// Opaque cursor as accepted by Native Last-Event-ID.
    pub id: Option<String>,
    pub frame: ServerFrame,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Attached {
        session_id: String,
        route_generation: u64,
        current_node_id: String,
    },
    ProcessStarted {
        process_id: String,
        pid: Option<u32>,
    },
    Stdout {
        seq: u64,
        #[serde(rename = "data_base64", with = "base64_bytes")]
        data: Vec<u8>,
    },
    Stderr {
        seq: u64,
        #[serde(rename = "data_base64", with = "base64_bytes")]
        data: Vec<u8>,
    },
    ProcessExited {
        process_id: String,
        exit_code: i32,
        status: ProcessExitStatus,
        #[serde(default)]
        output_truncated: bool,
    },
    Error {
        code: String,
        message: String,
        retryable: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        details: Vec<ErrorDetail>,
    },
    ResyncRequired {
        reason: String,
    },
    Closed {
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

mod base64_bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(deserializer)?)
            .map_err(D::Error::custom)
    }
}

pub(crate) fn parse_events(
    chunks: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
) -> CommandEventStream {
    Box::pin(async_stream::try_stream! {
        let mut parser = EventParser::default();
        futures_util::pin_mut!(chunks);
        while let Some(chunk) = chunks.next().await {
            for byte in chunk? {
                if let Some(event) = parser.push(byte)? {
                    yield event;
                }
            }
        }
        // SSE dispatches only at a blank line. A partial event at EOF can
        // contain a partial exit and must not advance the resume cursor.
    })
}

#[derive(Default)]
struct EventParser {
    line: Vec<u8>,
    data: Vec<u8>,
    id: Option<String>,
    previous_cr: bool,
    had_first_line: bool,
}

impl EventParser {
    fn push(&mut self, byte: u8) -> Result<Option<CommandEvent>, Error> {
        let after_cr = self.previous_cr;
        self.previous_cr = byte == b'\r';
        match byte {
            b'\n' if after_cr => Ok(None),
            b'\n' | b'\r' => self.finish_line(),
            _ if self.line.len() == MAX_EVENT_BYTES => {
                Err(Error::Protocol("SSE line exceeds size limit"))
            }
            _ => {
                self.line.push(byte);
                Ok(None)
            }
        }
    }

    fn finish_line(&mut self) -> Result<Option<CommandEvent>, Error> {
        let line = if self.had_first_line {
            self.line.as_slice()
        } else {
            self.had_first_line = true;
            self.line
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&self.line)
        };
        if line.is_empty() {
            self.line.clear();
            if self.data.pop().is_none() {
                return Ok(None);
            }
            let frame = serde_json::from_slice(&self.data)?;
            self.data.clear();
            return Ok(Some(CommandEvent {
                id: self.id.clone(),
                frame,
            }));
        }

        let (field, value) =
            line.iter()
                .position(|&byte| byte == b':')
                .map_or((line, &[][..]), |colon| {
                    let value = &line[colon + 1..];
                    (&line[..colon], value.strip_prefix(b" ").unwrap_or(value))
                });
        match field {
            b"data" => {
                if value.len() >= MAX_EVENT_BYTES - self.data.len() {
                    return Err(Error::Protocol("SSE event exceeds size limit"));
                }
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
            b"id" if value.is_empty() => self.id = None,
            b"id" => {
                let value = std::str::from_utf8(value)
                    .map_err(|_| Error::Protocol("invalid SSE cursor"))?;
                if !value.bytes().all(|b| b.is_ascii_digit()) || value.parse::<i64>().is_err() {
                    return Err(Error::Protocol("invalid SSE cursor"));
                }
                self.id = Some(value.to_owned());
            }
            _ => {}
        }
        self.line.clear();
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CommandReadOptions {
    /// Total allowance for attach, stream, reattach, and fallback lookup.
    pub deadline: Duration,
    /// Maximum time without a complete SSE frame.
    pub idle_timeout: Duration,
    /// Maximum additional attachments after the initial attempt.
    pub reattaches: u8,
    /// Aggregate limit for captured stdout and stderr.
    pub max_output_bytes: usize,
}

impl Default for CommandReadOptions {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(120),
            idle_timeout: Duration::from_secs(30),
            reattaches: 2,
            max_output_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitSource {
    Stream,
    ProcessStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i32,
    pub exit_status: ProcessExitStatus,
    pub signal: Option<i32>,
    pub exit_source: ExitSource,
    pub output_complete: bool,
    /// All applicable causes, including simultaneous local and upstream limits.
    pub truncation_reasons: Vec<OutputTruncationReason>,
}

impl SpaceClient {
    pub async fn collect_command_output(
        &self,
        command: &Command,
        options: CommandReadOptions,
    ) -> Result<CommandOutput, Error> {
        timeout(options.deadline, self.read_command(command, options))
            .await
            .map_err(|_| Error::Deadline("command output"))?
    }

    async fn read_command(
        &self,
        command: &Command,
        options: CommandReadOptions,
    ) -> Result<CommandOutput, Error> {
        let mut capture = Capture::default();
        for attempt in 0..=options.reattaches {
            let pending = self.attach_command_events(command, capture.last_event_id.as_deref());
            let mut stream = match timeout(options.idle_timeout, pending).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(error)) if stale_attachment(&error) && attempt != 0 => break,
                Ok(Err(error)) => {
                    if !interrupted(&error) {
                        return Err(error);
                    }
                    if attempt < options.reattaches {
                        let delay = error
                            .http_failure()
                            .and_then(|failure| failure.retry_after)
                            .unwrap_or(REATTACH_DELAY);
                        sleep(delay).await;
                    }
                    continue;
                }
                Err(_) => continue,
            };
            if attempt != 0 && capture.last_seq.is_some() && capture.last_event_id.is_none() {
                capture.mark(OutputTruncationReason::ResyncRequired);
            }
            while let Ok(Some(event)) = timeout(options.idle_timeout, stream.next()).await {
                let event = match event {
                    Ok(event) => event,
                    Err(error) if interrupted(&error) => break,
                    Err(error) => return Err(error),
                };
                if event.id.is_some() {
                    capture.last_event_id = event.id;
                }
                match event.frame {
                    ServerFrame::Stdout { seq, data } => {
                        capture.output(seq, data, false, options.max_output_bytes)
                    }
                    ServerFrame::Stderr { seq, data } => {
                        capture.output(seq, data, true, options.max_output_bytes)
                    }
                    ServerFrame::ResyncRequired { .. } => {
                        capture.mark(OutputTruncationReason::ResyncRequired)
                    }
                    ServerFrame::ProcessExited {
                        process_id,
                        exit_code,
                        status,
                        output_truncated,
                    } => {
                        if process_id != command.process_id {
                            return Err(Error::Protocol("exit belongs to another process"));
                        }
                        if output_truncated {
                            capture.mark(OutputTruncationReason::UpstreamTruncated);
                        }
                        return Ok(capture.finish(exit_code, status, None, ExitSource::Stream));
                    }
                    ServerFrame::Closed { .. }
                    | ServerFrame::Error {
                        retryable: true, ..
                    } => break,
                    ServerFrame::Error {
                        code,
                        message,
                        details,
                        retryable,
                    } => {
                        return Err(Error::CommandStream(Box::new(ApiFailure {
                            code,
                            message,
                            retryable,
                            details,
                            request_id: None,
                        })));
                    }
                    _ => {}
                }
            }
            drop(stream);
            if attempt < options.reattaches {
                sleep(REATTACH_DELAY).await;
            }
        }

        // Reading the retained process outcome is safe after a lost stream. It
        // provides no evidence that all output made it to this client.
        match self
            .get_process(&command.sandbox_id, &command.process_id)
            .await
        {
            Ok(process)
                if process.process_id == command.process_id
                    && process.state == Some(ProcessState::Exited) =>
            {
                if let Some(exit_code) = process.exit_code {
                    capture.mark(OutputTruncationReason::RecoveredExitOnly);
                    return Ok(capture.finish(
                        exit_code,
                        process.exit_status.unwrap_or(ProcessExitStatus::Unknown),
                        process.signal,
                        ExitSource::ProcessStatus,
                    ));
                }
            }
            Err(error)
                if !error
                    .http_failure()
                    .is_some_and(|failure| failure.status == StatusCode::NOT_FOUND) =>
            {
                return Err(error);
            }
            _ => {}
        }
        Err(Error::CommandExitUnknown)
    }
}

fn stale_attachment(error: &Error) -> bool {
    error.http_failure().is_some_and(|failure| {
        matches!(
            failure.status,
            StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND
        )
    })
}

fn interrupted(error: &Error) -> bool {
    matches!(error, Error::Transport(_) | Error::Deadline(_))
        || error
            .http_failure()
            .and_then(|failure| failure.error.as_ref())
            .is_some_and(|error| error.retryable)
}

#[derive(Default)]
struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    last_event_id: Option<String>,
    last_seq: Option<u64>,
    truncation_reasons: Vec<OutputTruncationReason>,
}

impl Capture {
    fn output(&mut self, seq: u64, data: Vec<u8>, stderr: bool, max: usize) {
        // Native sequences cover both channels and resume after the last
        // retained cursor. They can also be replayed from the window's start.
        if self.last_seq.is_some_and(|last| seq <= last) {
            return;
        }
        self.last_seq = Some(seq);
        let remaining = max - self.stdout.len() - self.stderr.len();
        let target = if stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        target.extend_from_slice(&data[..data.len().min(remaining)]);
        if data.len() > remaining {
            self.mark(OutputTruncationReason::GatewayLimit);
        }
    }

    fn mark(&mut self, reason: OutputTruncationReason) {
        if !self.truncation_reasons.contains(&reason) {
            self.truncation_reasons.push(reason);
        }
    }

    fn finish(
        self,
        exit_code: i32,
        exit_status: ProcessExitStatus,
        signal: Option<i32>,
        exit_source: ExitSource,
    ) -> CommandOutput {
        CommandOutput {
            stdout: self.stdout,
            stderr: self.stderr,
            exit_code,
            exit_status,
            signal,
            exit_source,
            output_complete: self.truncation_reasons.is_empty(),
            truncation_reasons: self.truncation_reasons,
        }
    }
}

#[cfg(test)]
mod tests;
