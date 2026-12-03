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
    Gateway, GatewayError,
    api::{CODE_SCHEMA, RESULT_SCHEMA, error_document},
    policy::decode_run_code,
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
        let input = Arc::new(CODE_SCHEMA.as_object().expect("tool input object").clone());
        let output = Arc::new(
            RESULT_SCHEMA
                .as_object()
                .expect("tool result object")
                .clone(),
        );
        let tool = Tool::new(
            "run_code",
            "Run code in the session's SPACE workspace",
            input,
        )
        .with_raw_output_schema(output);
        Ok(ListToolsResult::with_all_items(vec![tool]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = if request.name != "run_code" {
            Err(GatewayError::Invalid("unsupported tool"))
        } else {
            match decode_run_code(Value::Object(request.arguments.unwrap_or_default())) {
                // rmcp binds this token to the RequestId within its MCP session.
                // The gateway binds the same token to the durable call selected by
                // call_id, so notifications/cancelled and HTTP cancel share one path.
                Ok(input) => self.0.run_code_with_cancel(input, context.ct).await,
                Err(error) => Err(error),
            }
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
