use std::sync::Arc;

use rmcp::{
    RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::Value;

use crate::{
    Gateway,
    api::{BROWSER_SCHEMA, CODE_SCHEMA, COMPUTER_SCHEMA, RESULT_SCHEMA, error_document},
    tools::ToolInput,
};

#[derive(Clone)]
struct McpGateway(Gateway);

impl ServerHandler for McpGateway {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info.name = "agent-tool-gateway".to_owned();
        info.server_info.version = env!("CARGO_PKG_VERSION").to_owned();
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let output = Arc::new(
            RESULT_SCHEMA
                .as_object()
                .expect("tool result object")
                .clone(),
        );
        let tools = [
            (
                "run_code",
                "Run code in the session's SPACE workspace",
                &*CODE_SCHEMA,
            ),
            (
                "run_browser",
                "Control Chromium in the session's SPACE workspace",
                &*BROWSER_SCHEMA,
            ),
            (
                "run_computer",
                "Observe and control the desktop in the session's SPACE workspace",
                &*COMPUTER_SCHEMA,
            ),
        ]
        .into_iter()
        .map(|(name, description, input)| {
            Tool::new(
                name,
                description,
                Arc::new(input.as_object().expect("tool input object").clone()),
            )
            .with_raw_output_schema(output.clone())
        })
        .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = match ToolInput::decode(
            &request.name,
            Value::Object(request.arguments.unwrap_or_default()),
        ) {
            // rmcp's request token and HTTP cancel both reach the durable call.
            Ok(input) => self.0.run_tool(input, context.ct).await,
            Err(error) => Err(error),
        };
        let (body, is_error) = match result {
            Ok(result) => {
                let is_error = result.error.is_some();
                (
                    serde_json::to_value(result).map_err(|_| {
                        ErrorData::internal_error("unable to encode tool result", None)
                    })?,
                    is_error,
                )
            }
            Err(error) => (error_document(error.tool_error()), true),
        };
        let content = vec![ContentBlock::text(body.to_string())];
        let mut result = if is_error {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        result.structured_content = Some(body);
        Ok(CallToolResponse::Complete(result))
    }
}

pub(crate) fn streamable_http(
    gateway: Gateway,
    allowed_hosts: Vec<String>,
    max_body: usize,
) -> StreamableHttpService<impl ServerHandler + Clone, LocalSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(allowed_hosts)
        .with_max_request_body_bytes(max_body)
        .with_legacy_session_mode(true)
        .with_cancellation_token(gateway.0.shutdown.clone());
    StreamableHttpService::new(
        move || Ok(McpGateway(gateway.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

pub async fn serve_stdio(gateway: Gateway) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let service = McpGateway(gateway.clone())
        .serve_with_ct(rmcp::transport::stdio(), gateway.0.shutdown.clone())
        .await?;
    service.waiting().await?;
    Ok(())
}
