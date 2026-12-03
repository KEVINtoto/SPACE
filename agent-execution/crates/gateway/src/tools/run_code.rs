use std::{future::Future, time::Duration};

use agent_sandbox_protocol::{
    ProcessOutcome, RunCodeInput, RunCodeResult, ToolCallResponse, ToolCallStatus, ToolErrorCode,
    envelope::SandboxUsageSnapshot,
    policy::MAX_FILE_BYTES,
    tools::{CodeLanguage, OutputTruncationReason},
};
use agent_space_client::{
    Error as SpaceError,
    models::{
        Command, CreateCommandRequest, FileReadRequest, FileRemoveRequest, FileStatRequest,
        FileType, FileWriteBatchEntry, FileWriteBatchRequest, FileWriteRequest, Process,
        ProcessExitStatus, ProcessState, SandboxState,
    },
    sse::{CommandOutput, CommandReadOptions, ExitSource},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::TryStreamExt;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    Gateway, GatewayError,
    error::tool_error,
    policy::{CodePaths, SCRIPT_DIR},
    state::response_for,
    store::CallRow,
    workspace::not_found,
};

const GUEST_USER: &str = "user";
const TERM: i32 = 15;

#[derive(Clone, Copy, Debug)]
enum Stop {
    Cancel,
    Timeout,
}

#[derive(Debug)]
enum WriteError {
    Interrupted(Stop),
    Definite(GatewayError),
    Ambiguous,
}

impl Gateway {
    pub(crate) async fn execute_code(
        &self,
        row: &CallRow,
        input: RunCodeInput,
        paths: Result<CodePaths, GatewayError>,
        cancel: &CancellationToken,
    ) -> Result<ToolCallResponse, GatewayError> {
        let start = Instant::now();
        let mut response = response_for(row);
        if cancel.is_cancelled() {
            mark_stopped(&mut response, Stop::Cancel);
            return Ok(response);
        }
        let paths = match paths {
            Ok(paths) => paths,
            Err(error) => {
                response.error = Some(error.tool_error());
                return Ok(response);
            }
        };
        let import_writes = match self.prepare_imports(&input, &paths, cancel).await {
            Ok(writes) => writes,
            Err(error) => {
                handle_write_error(&mut response, error);
                return Ok(response);
            }
        };
        response.usage.input_bytes =
            paths.input_bytes + import_writes.iter().map(|(_, size)| *size).sum::<u64>();
        let lease = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                mark_stopped(&mut response, Stop::Cancel);
                return Ok(response);
            }
            lease = self.code_lease(&row.workspace_id) => match lease {
                Ok(lease) => lease,
                Err(error) => {
                    response.error = Some(error.tool_error());
                    return Ok(response);
                }
            }
        };
        let sandbox = &lease.sandbox;
        response.sandbox_id = Some(sandbox.clone());
        let script = script_path(input.language);
        let launched = self.command_request(&input, &paths.cwd, &script);
        if launched.validate().is_err() {
            response.error =
                Some(GatewayError::Quota("command exceeds the SPACE argv limit").tool_error());
            return Ok(response);
        }

        if cancel.is_cancelled()
            || !self
                .0
                .store
                .dispatch(&row.call_id, sandbox, &script)
                .await?
        {
            mark_stopped(&mut response, Stop::Cancel);
            return Ok(response);
        }
        let deadline = Instant::now() + Duration::from_millis(input.timeout_ms);
        let staged = self
            .stage_files(
                row,
                &input,
                paths.files,
                import_writes,
                sandbox,
                &script,
                deadline,
                cancel,
            )
            .await;

        let mut safe_to_remove = true;
        match staged {
            Err(error) => {
                safe_to_remove = !matches!(error, WriteError::Ambiguous);
                handle_write_error(&mut response, error);
            }
            Ok(()) => match self
                .create_code_command(row, sandbox, &launched, deadline, cancel)
                .await
            {
                Err(error) => handle_write_error(&mut response, error),
                Ok(command) => {
                    if command.sandbox_id != *sandbox {
                        mark_unknown(&mut response);
                    } else if let Err(error) = self
                        .0
                        .store
                        .record_process(&row.call_id, &command.process_id)
                        .await
                    {
                        let _ = self.revoke_command(&command).await;
                        self.cleanup_script(row, sandbox, &script, &mut response)
                            .await;
                        return Err(error.into());
                    } else if cancel.is_cancelled() || Instant::now() >= deadline {
                        let _ = self.revoke_command(&command).await;
                        mark_stopped(
                            &mut response,
                            if cancel.is_cancelled() {
                                Stop::Cancel
                            } else {
                                Stop::Timeout
                            },
                        );
                    } else {
                        safe_to_remove = self
                            .execute_command(&command, deadline, cancel, &mut response)
                            .await;
                        if response.status == ToolCallStatus::Succeeded
                            || response.status == ToolCallStatus::Failed
                        {
                            self.collect_outputs(
                                sandbox,
                                &paths.collections,
                                deadline,
                                cancel,
                                &mut response,
                            )
                            .await;
                        }
                    }
                }
            },
        }
        if safe_to_remove {
            self.cleanup_script(row, sandbox, &script, &mut response)
                .await;
        }
        if self.0.config.policy.sample_sandbox_stats
            && let Ok(Ok(stats)) = timeout(
                self.0.config.process_control_timeout,
                self.0.space.get_stats(sandbox),
            )
            .await
        {
            response.usage.sandbox_snapshot = Some(SandboxUsageSnapshot {
                cpu_usage_usec: stats.cpu_usage_usec,
                memory_current: stats.memory_current,
                network_tx_bytes: stats.network_tx_bytes,
                network_rx_bytes: stats.network_rx_bytes,
            });
        }
        response.usage.wall_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(response)
    }

    async fn prepare_imports(
        &self,
        input: &RunCodeInput,
        paths: &CodePaths,
        cancel: &CancellationToken,
    ) -> Result<Vec<(FileWriteRequest, u64)>, WriteError> {
        let mut total = 0usize;
        let mut writes = Vec::with_capacity(paths.imports.len());
        for (item, path) in input.import_artifacts.iter().zip(&paths.imports) {
            let artifact = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(WriteError::Interrupted(Stop::Cancel)),
                artifact = async {
                    let meta = self.0.artifacts.metadata(self.tenant(), &item.artifact_id).await?;
                    let size = usize::try_from(meta.size_bytes).map_err(|_| GatewayError::Quota("artifact import exceeds the file limit"))?;
                    total = total.saturating_add(size);
                    if size > MAX_FILE_BYTES || total > self.0.config.quotas.max_artifact_bytes {
                        return Err(GatewayError::Quota("artifact import exceeds the byte limit"));
                    }
                    self.0.artifacts.read(self.tenant(), &item.artifact_id).await.map_err(Into::into)
                } => artifact.map_err(WriteError::Definite)?,
            };
            let data = tokio::task::spawn_blocking(move || STANDARD.encode(artifact.data))
                .await
                .map_err(|_| WriteError::Definite(GatewayError::Internal))?;
            writes.push((write_request(path, data), artifact.reference.size_bytes));
        }
        Ok(writes)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the recorded call and bounded guest file transaction share one deadline"
    )]
    async fn stage_files(
        &self,
        row: &CallRow,
        input: &RunCodeInput,
        paths: Vec<String>,
        imports: Vec<(FileWriteRequest, u64)>,
        sandbox: &str,
        script: &str,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<(), WriteError> {
        if !paths.is_empty() {
            let batch = FileWriteBatchRequest {
                entries: paths
                    .into_iter()
                    .zip(&input.files)
                    .map(|(path, file)| FileWriteBatchEntry {
                        path,
                        data_base64: file.data_base64.clone(),
                        append: false,
                    })
                    .collect(),
                user: Some(GUEST_USER.to_owned()),
                parents: true,
            };
            self.send_write(
                deadline,
                cancel,
                self.0
                    .space
                    .write_file_batch(sandbox, &batch, &format!("{}:files", row.call_id)),
            )
            .await?;
        }
        for (index, (request, _)) in imports.into_iter().enumerate() {
            let key = format!("{}:import:{index}", row.call_id);
            self.send_write(
                deadline,
                cancel,
                self.0.space.write_file(sandbox, &request, &key),
            )
            .await?;
        }
        let code = input.code.clone();
        let payload = tokio::task::spawn_blocking(move || STANDARD.encode(code))
            .await
            .map_err(|_| WriteError::Definite(GatewayError::Internal))?;
        let request = write_request(script, payload);
        self.send_write(
            deadline,
            cancel,
            self.0
                .space
                .write_file(sandbox, &request, &format!("{}:source", row.call_id)),
        )
        .await?;
        Ok(())
    }

    async fn create_code_command(
        &self,
        row: &CallRow,
        sandbox: &str,
        request: &CreateCommandRequest,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Command, WriteError> {
        self.send_write(
            deadline,
            cancel,
            self.0.space.create_command(sandbox, request, &row.call_id),
        )
        .await
    }

    async fn send_write<T>(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
        request: impl Future<Output = Result<T, SpaceError>>,
    ) -> Result<T, WriteError> {
        if cancel.is_cancelled() {
            return Err(WriteError::Interrupted(Stop::Cancel));
        }
        if Instant::now() >= deadline {
            return Err(WriteError::Interrupted(Stop::Timeout));
        }
        // Sending a request can outlive its response. Resolve it once before
        // considering the next mutation so cancellation never causes a replay.
        match timeout_at(deadline, request).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) if definite_rejection(&error) => {
                Err(WriteError::Definite(GatewayError::Space(error)))
            }
            Ok(Err(_)) | Err(_) => Err(WriteError::Ambiguous),
        }
    }

    async fn execute_command(
        &self,
        command: &Command,
        deadline: Instant,
        cancel: &CancellationToken,
        response: &mut ToolCallResponse,
    ) -> bool {
        let control = self.0.config.process_control_timeout;
        let grace = self.0.config.stop_grace;
        let options = CommandReadOptions {
            deadline: deadline.saturating_duration_since(Instant::now())
                + grace
                + control.saturating_mul(3),
            idle_timeout: Duration::from_secs(15),
            reattaches: 3,
            max_output_bytes: self.0.config.quotas.max_output_bytes,
        };
        let capture = self.0.space.collect_command_output(command, options);
        tokio::pin!(capture);
        let reason = tokio::select! {
            biased;
            outcome = &mut capture => {
                return match outcome {
                    Ok(output) => { observe(response, output, None); true }
                    Err(_) => {
                        if let Some(output) = self.retained_exit(command).await {
                            observe(response, output, None);
                            true
                        } else {
                            mark_unknown(response);
                            false
                        }
                    }
                };
            }
            () = cancel.cancelled() => Stop::Cancel,
            () = tokio::time::sleep_until(deadline) => Stop::Timeout,
        };

        if let Some(output) = self.retained_exit(command).await {
            observe(response, output, None);
            return true;
        }
        let terminate = self
            .0
            .space
            .signal_process(&command.sandbox_id, &command.process_id, TERM);
        let signal_sent = matches!(timeout(control, terminate).await, Ok(Ok(result)) if result.ok);
        let mut capture_pending = true;
        if let Some(output) = wait_capture(&mut capture, &mut capture_pending, grace).await {
            observe(response, output, signal_sent.then_some(reason));
            return true;
        }
        if let Some(output) = self.retained_exit(command).await {
            observe(response, output, signal_sent.then_some(reason));
            return true;
        }
        let kill = self
            .0
            .space
            .kill_process(&command.sandbox_id, &command.process_id);
        let kill_sent = matches!(timeout(control, kill).await, Ok(Ok(result)) if result.ok);
        let output = wait_capture(&mut capture, &mut capture_pending, control).await;
        let output = match output {
            Some(output) => Some(output),
            None => self.wait_retained_exit(command, control).await,
        };
        if let Some(output) = output {
            observe(
                response,
                output,
                (signal_sent || kill_sent).then_some(reason),
            );
            true
        } else {
            mark_unknown(response);
            false
        }
    }

    async fn retained_exit(&self, command: &Command) -> Option<CommandOutput> {
        self.read_retained_exit(&command.sandbox_id, &command.process_id)
            .await
    }

    async fn read_retained_exit(&self, sandbox: &str, process: &str) -> Option<CommandOutput> {
        let result = timeout(
            self.0.config.process_control_timeout,
            self.0.space.get_process(sandbox, process),
        )
        .await;
        let record = result.ok()?.ok()?;
        if record.process_id != process {
            return None;
        }
        recovered_output(record)
    }

    async fn wait_retained_exit(
        &self,
        command: &Command,
        budget: Duration,
    ) -> Option<CommandOutput> {
        timeout(budget, async {
            loop {
                if let Some(output) = self.retained_exit(command).await {
                    return output;
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .ok()
    }

    async fn revoke_command(&self, command: &Command) -> Result<(), GatewayError> {
        timeout(
            self.0.config.process_control_timeout,
            self.0
                .space
                .revoke_session(&command.sandbox_id, &command.session_id),
        )
        .await
        .map_err(|_| GatewayError::Unavailable)??;
        Ok(())
    }

    pub(crate) async fn recover_interrupted_call(&self, row: &CallRow) -> ToolCallResponse {
        let mut response = response_for(row);
        if let Some(sandbox) = row.sandbox_id.as_deref() {
            if let Some(process) = row.process_id.as_deref() {
                if let Some(output) = self.read_retained_exit(sandbox, process).await {
                    observe(&mut response, output, None);
                } else {
                    mark_unknown(&mut response);
                    return response;
                }
            } else {
                mark_unknown(&mut response);
            }
            if let Some(script) = row.script_path.as_deref() {
                self.cleanup_script(row, sandbox, script, &mut response)
                    .await;
            }
        } else {
            mark_unknown(&mut response);
        }
        response
    }

    async fn cleanup_script(
        &self,
        row: &CallRow,
        sandbox: &str,
        script: &str,
        response: &mut ToolCallResponse,
    ) {
        if !self.remove_script(&row.call_id, sandbox, script).await {
            response
                .warnings
                .push("temporary script cleanup will be retried".to_owned());
        }
    }

    async fn remove_script(&self, id: &str, sandbox: &str, script: &str) -> bool {
        let file = FileRemoveRequest {
            path: script.to_owned(),
            recursive: false,
            user: Some(GUEST_USER.to_owned()),
        };
        let key = format!("{id}:cleanup");
        let result = timeout(
            self.0.config.process_control_timeout,
            self.0.space.remove_file(sandbox, &file, &key),
        )
        .await;
        let removed = match result {
            Ok(Ok(result)) => result.ok,
            Ok(Err(error)) => not_found(&error),
            Err(_) => false,
        };
        removed && self.0.store.clear_script(id).await.is_ok()
    }

    pub(crate) async fn cleanup_finished_scripts(
        &self,
        cursor: &mut String,
    ) -> Result<(), GatewayError> {
        let now = jiff::Timestamp::now().as_second();
        let pending = self.0.store.pending_script_cleanup(cursor).await?;
        // A suspended or unavailable sandbox must not block later entries.
        *cursor = pending
            .last()
            .map(|record| record.call_id.clone())
            .unwrap_or_default();
        for record in pending {
            match timeout(
                self.0.config.process_control_timeout,
                self.0.space.get_sandbox(&record.sandbox_id),
            )
            .await
            {
                Ok(Ok(sandbox)) if sandbox.state == SandboxState::Running => {}
                Ok(Err(error)) if not_found(&error) => {
                    self.0.store.clear_script(&record.call_id).await?;
                    continue;
                }
                _ => continue,
            }
            let age = now.saturating_sub(record.completed_at);
            let ready = if let Some(process) = &record.process_id {
                match timeout(
                    self.0.config.process_control_timeout,
                    self.0.space.get_process(&record.sandbox_id, process),
                )
                .await
                {
                    Ok(Ok(process)) => process.state == Some(ProcessState::Exited),
                    Ok(Err(error)) if not_found(&error) => age >= 240,
                    _ => false,
                }
            } else {
                // A script upload can finish after the client loses its
                // response. Let the Native file RPC's wake and transfer
                // budget elapse before cleaning a call with no process.
                age >= 240
            };
            if ready {
                self.remove_script(&record.call_id, &record.sandbox_id, &record.script_path)
                    .await;
            }
        }
        Ok(())
    }

    async fn collect_outputs(
        &self,
        sandbox: &str,
        paths: &[String],
        deadline: Instant,
        cancel: &CancellationToken,
        response: &mut ToolCallResponse,
    ) {
        if paths.is_empty() {
            return;
        }
        let collection = self.collect_files(sandbox, paths, response);
        tokio::select! {
            () = cancel.cancelled() => response.warnings.push("artifact collection was cancelled after process exit".to_owned()),
            result = timeout_at(deadline, collection) => match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    response.status = ToolCallStatus::Failed;
                    response.error = Some(error.tool_error());
                }
                Err(_) => response.warnings.push("artifact collection exceeded the call deadline".to_owned()),
            }
        }
    }

    async fn collect_files(
        &self,
        sandbox: &str,
        paths: &[String],
        response: &mut ToolCallResponse,
    ) -> Result<(), GatewayError> {
        let mut remaining = self.0.config.quotas.max_artifact_bytes as u64;
        for path in paths {
            let args = FileStatRequest {
                path: path.clone(),
                user: Some(GUEST_USER.to_owned()),
            };
            let found = self.0.space.stat_file(sandbox, &args).await;
            let info = match found {
                Ok(found) => found.entry,
                Err(error) if not_found(&error) => {
                    response
                        .warnings
                        .push("requested artifact path was unavailable".to_owned());
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if info.file_type != FileType::File || info.link_count.is_some_and(|count| count != 1) {
                return Err(GatewayError::Policy(
                    "artifacts must be regular files with a single link",
                ));
            }
            let limit = remaining.min(MAX_FILE_BYTES as u64);
            if info.size_bytes > limit {
                return Err(GatewayError::Quota(
                    "artifact collection exceeds the byte limit",
                ));
            }
            let args = FileReadRequest {
                path: path.clone(),
                offset: 0,
                length: info.size_bytes.saturating_add(1).min(MAX_FILE_BYTES as u64),
                user: Some(GUEST_USER.to_owned()),
            };
            let data = self
                .0
                .space
                .read_file(sandbox, &args)
                .await?
                .try_fold(Vec::new(), |mut output, chunk| async move {
                    output.extend_from_slice(&chunk);
                    Ok(output)
                })
                .await?;
            if data.len() as u64 != info.size_bytes {
                return Err(GatewayError::Policy(
                    "artifact file changed during collection",
                ));
            }
            remaining -= data.len() as u64;
            response.artifacts.push(
                self.0
                    .artifacts
                    .put(self.tenant(), data.into(), path)
                    .await?,
            );
        }
        Ok(())
    }

    fn command_request(&self, input: &RunCodeInput, cwd: &str, path: &str) -> CreateCommandRequest {
        let guest_timeout = Duration::from_millis(input.timeout_ms)
            + self.0.config.stop_grace
            + self.0.config.process_control_timeout.saturating_mul(3);
        let launcher = r#"if [ "$(/usr/bin/uname -s)" = Darwin ]; then
    shift 2
    exec "$@"
fi
printf '%s\n' 500 > /proc/self/oom_score_adj || exit 125
exec /usr/bin/prlimit "--as=$1" "--nproc=$2" -- "$3" "$4""#;
        let interpreter = match input.language {
            CodeLanguage::Python => "python3",
            CodeLanguage::Shell => "/bin/bash",
            CodeLanguage::Node => "node",
        };
        CreateCommandRequest {
            command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                launcher.to_owned(),
                "agent-run".to_owned(),
                (u64::from(self.0.config.quotas.process_memory_mib) * 1024 * 1024).to_string(),
                self.0.config.quotas.process_tasks.to_string(),
                interpreter.to_owned(),
                path.to_owned(),
            ],
            cwd: Some(cwd.to_owned()),
            env: input.env.clone(),
            stdin: Some(false),
            user: Some(GUEST_USER.to_owned()),
            timeout: Some(format!(
                "{}.{:03}s",
                guest_timeout.as_secs(),
                guest_timeout.subsec_millis()
            )),
            ..Default::default()
        }
    }
}

fn script_path(language: CodeLanguage) -> String {
    let suffix = match language {
        CodeLanguage::Python => "py",
        CodeLanguage::Shell => "sh",
        CodeLanguage::Node => "js",
    };
    format!("{SCRIPT_DIR}/run_{}.{suffix}", Uuid::now_v7())
}

fn write_request(path: &str, payload: String) -> FileWriteRequest {
    FileWriteRequest {
        path: path.to_owned(),
        data_base64: payload,
        append: false,
        user: Some(GUEST_USER.to_owned()),
        parents: true,
    }
}

fn definite_rejection(error: &SpaceError) -> bool {
    matches!(
        error,
        SpaceError::InvalidInput(_) | SpaceError::FilePayload(_)
    ) || error.http_failure().is_some_and(|error| {
        error.status.is_client_error()
            && error.status != http::StatusCode::REQUEST_TIMEOUT
            && error.error.is_some()
    })
}

fn recovered_output(process: Process) -> Option<CommandOutput> {
    if process.state != Some(ProcessState::Exited) {
        return None;
    }
    Some(CommandOutput {
        stdout: Vec::new(),
        stderr: Vec::new(),
        exit_code: process.exit_code?,
        exit_status: process.exit_status.unwrap_or(ProcessExitStatus::Unknown),
        signal: process.signal,
        exit_source: ExitSource::ProcessStatus,
        output_complete: false,
        truncation_reasons: vec![OutputTruncationReason::RecoveredExitOnly],
    })
}

async fn wait_capture(
    capture: &mut (impl Future<Output = Result<CommandOutput, SpaceError>> + Unpin),
    pending: &mut bool,
    budget: Duration,
) -> Option<CommandOutput> {
    if !*pending {
        sleep(budget).await;
        return None;
    }
    match timeout(budget, capture).await {
        Ok(outcome) => {
            *pending = false;
            outcome.ok()
        }
        Err(_) => None,
    }
}

fn observe(response: &mut ToolCallResponse, output: CommandOutput, requested_stop: Option<Stop>) {
    use OutputTruncationReason as Reason;
    let signal = output.signal.or_else(|| {
        (129..=192)
            .contains(&output.exit_code)
            .then_some(output.exit_code - 128)
    });
    let outcome = match output.exit_status {
        ProcessExitStatus::Exited => ProcessOutcome::Exited(output.exit_code),
        ProcessExitStatus::Signaled => {
            signal.map_or(ProcessOutcome::Unknown, ProcessOutcome::Signaled)
        }
        ProcessExitStatus::TimedOut => ProcessOutcome::TimedOut(signal),
        ProcessExitStatus::Unknown => ProcessOutcome::Unknown,
    };
    response.usage.output_bytes = (output.stdout.len() + output.stderr.len()) as u64;
    let truncation_reason = [
        Reason::RecoveredExitOnly,
        Reason::ResyncRequired,
        Reason::UpstreamTruncated,
        Reason::GatewayLimit,
    ]
    .into_iter()
    .find(|reason| output.truncation_reasons.contains(reason));
    for reason in output
        .truncation_reasons
        .iter()
        .filter(|&&reason| Some(reason) != truncation_reason)
    {
        response.warnings.push(
            match reason {
                Reason::RecoveredExitOnly => "exit was recovered without a complete stream",
                Reason::ResyncRequired => "SPACE reported an output resynchronization",
                Reason::UpstreamTruncated => "SPACE truncated upstream output",
                Reason::GatewayLimit => "gateway capture limit reached",
            }
            .to_owned(),
        );
    }
    response.result = serde_json::to_value(RunCodeResult {
        outcome,
        exit_code: Some(output.exit_code),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        output_complete: output.output_complete,
        truncation_reason,
    })
    .expect("run_code result is serializable");

    if let Some(stop) = requested_stop {
        mark_stopped(response, stop);
    } else {
        match outcome {
            ProcessOutcome::Exited(0) => response.status = ToolCallStatus::Succeeded,
            ProcessOutcome::TimedOut(_) => mark_stopped(response, Stop::Timeout),
            ProcessOutcome::Unknown => mark_unknown(response),
            _ => {
                response.status = ToolCallStatus::Failed;
                response.error = Some(tool_error(
                    ToolErrorCode::GuestError,
                    "guest command exited unsuccessfully",
                    false,
                ));
            }
        }
    }
}

fn handle_write_error(response: &mut ToolCallResponse, error: WriteError) {
    match error {
        WriteError::Interrupted(stop) => mark_stopped(response, stop),
        WriteError::Definite(error) => {
            response.status = ToolCallStatus::Failed;
            response.error = Some(error.tool_error());
        }
        WriteError::Ambiguous => mark_unknown(response),
    }
}

fn mark_unknown(response: &mut ToolCallResponse) {
    response.status = ToolCallStatus::Indeterminate;
    response.error = Some(tool_error(
        ToolErrorCode::OutcomeUnknown,
        "the command outcome could not be established",
        false,
    ));
}

fn mark_stopped(response: &mut ToolCallResponse, stop: Stop) {
    let (status, code, message) = match stop {
        Stop::Cancel => (
            ToolCallStatus::Cancelled,
            ToolErrorCode::Cancelled,
            "call cancelled",
        ),
        Stop::Timeout => (
            ToolCallStatus::TimedOut,
            ToolErrorCode::Timeout,
            "command deadline elapsed",
        ),
    };
    response.status = status;
    response.error = Some(tool_error(code, message, false));
}

pub(crate) fn stopped_before_start(row: &CallRow) -> ToolCallResponse {
    let mut response = response_for(row);
    mark_stopped(&mut response, Stop::Cancel);
    response
}
