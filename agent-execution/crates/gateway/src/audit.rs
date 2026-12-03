use agent_sandbox_protocol::{ToolCallResponse, ToolErrorCode};

pub(crate) struct AuditEvent<'a> {
    pub tenant_id: &'a str,
    pub workspace_id: &'a str,
    pub call_id: Option<&'a str>,
    pub sandbox_id: Option<&'a str>,
    pub event: &'static str,
    pub state: &'a str,
    pub error_code: Option<ToolErrorCode>,
    pub wall_ms: Option<u64>,
}

impl<'a> AuditEvent<'a> {
    pub(crate) fn completion(
        tenant_id: &'a str,
        response: &'a ToolCallResponse,
        state: &'a str,
    ) -> Self {
        Self {
            tenant_id,
            workspace_id: &response.workspace_id,
            call_id: Some(&response.call_id),
            sandbox_id: response.sandbox_id.as_deref(),
            event: "call_completed",
            state,
            error_code: response.error.as_ref().map(|error| error.code),
            wall_ms: Some(response.usage.wall_ms),
        }
    }

    pub(crate) fn log(&self) {
        tracing::info!(
            target: "agent_tool_gateway::audit",
            tenant_id = self.tenant_id,
            workspace_id = self.workspace_id,
            call_id = self.call_id,
            sandbox_id = self.sandbox_id,
            event = self.event,
            state = self.state,
            error_code = ?self.error_code,
            wall_ms = self.wall_ms,
        );
    }
}
