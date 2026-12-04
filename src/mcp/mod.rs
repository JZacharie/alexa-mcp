pub mod types;

use crate::alexa::{AlexaClient, ItemStatus};
use crate::metrics::MetricsRegistry;
use crate::telemetry::{now_unix_ns, OtlpAuditor, ToolCallAudit};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};
use types::*;

const PROTOCOL_STREAMABLE_HTTP: &str = "2025-03-26";
const PROTOCOL_LEGACY_SSE: &str = "2024-11-05";

/// MCP request handler exposing the Alexa shopping list toolset.
#[derive(Clone)]
pub struct McpHandler {
    alexa_client: Arc<AlexaClient>,
    metrics: Arc<MetricsRegistry>,
    otlp_auditor: Arc<OtlpAuditor>,
}

impl McpHandler {
    pub fn new(
        alexa_client: Arc<AlexaClient>,
        metrics: Arc<MetricsRegistry>,
        otlp_auditor: Arc<OtlpAuditor>,
    ) -> Self {
        Self {
            alexa_client,
            metrics,
            otlp_auditor,
        }
    }

    /// Declares the tools exposed over MCP.
    pub fn get_tools(&self) -> Vec<Tool> {
        vec![
            Tool {
                name: "alexa_get_shopping_list".to_string(),
                description: "Reads the Amazon Alexa shopping list. Returns every item with its id, name and completion state, plus active/completed counters.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "status": {
                            "type": "string",
                            "enum": ["all", "active", "completed"],
                            "description": "Which items to return (default: all)"
                        }
                    },
                    "required": []
                }),
                annotations: Some(ToolAnnotations {
                    read_only_hint: Some(true),
                    destructive_hint: Some(false),
                    idempotent_hint: Some(true),
                    open_world_hint: Some(true),
                }),
            },
            Tool {
                name: "alexa_add_item".to_string(),
                description: "Adds one or more items to the Alexa shopping list.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "item": { "type": "string", "description": "A single item name to add" },
                        "items": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Several item names to add at once"
                        }
                    },
                    "required": []
                }),
                annotations: Some(ToolAnnotations {
                    read_only_hint: Some(false),
                    destructive_hint: Some(false),
                    idempotent_hint: Some(false),
                    open_world_hint: Some(true),
                }),
            },
            Tool {
                name: "alexa_complete_item".to_string(),
                description: "Marks an Alexa shopping list item as completed, or reopens it.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "item": { "type": "string", "description": "Item id or exact name" },
                        "completed": { "type": "boolean", "description": "true to complete (default), false to reopen" }
                    },
                    "required": ["item"]
                }),
                annotations: Some(ToolAnnotations {
                    read_only_hint: Some(false),
                    destructive_hint: Some(false),
                    idempotent_hint: Some(true),
                    open_world_hint: Some(true),
                }),
            },
            Tool {
                name: "alexa_delete_item".to_string(),
                description: "Deletes an item from the Alexa shopping list.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "item": { "type": "string", "description": "Item id or exact name" }
                    },
                    "required": ["item"]
                }),
                annotations: Some(ToolAnnotations {
                    read_only_hint: Some(false),
                    destructive_hint: Some(true),
                    idempotent_hint: Some(true),
                    open_world_hint: Some(true),
                }),
            },
            Tool {
                name: "alexa_announce".to_string(),
                description: "Broadcasts a voice and display announcement to Alexa devices.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "message": { "type": "string", "description": "Announcement message to speak and display" },
                        "title": { "type": "string", "description": "Optional display title (default: Alerte Iris)" },
                        "locale": { "type": "string", "description": "Optional BCP-47 locale (default: fr-FR)" }
                    },
                    "required": ["message"]
                }),
                annotations: Some(ToolAnnotations {
                    read_only_hint: Some(false),
                    destructive_hint: Some(true),
                    idempotent_hint: Some(false),
                    open_world_hint: Some(true),
                }),
            },
            Tool {
                name: "alexa_get_cookies".to_string(),
                description: "Reads the live Amazon cookies from the browser session and returns them in the browser-extension export format (requires ALEXA_ALLOW_COOKIE_EXPORT=true). Optionally persists them (default) to ALEXA_COOKIES_OUTPUT.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "save": { "type": "boolean", "description": "Persist the cookies to the configured file (default: true)" }
                    },
                    "required": []
                }),
                annotations: Some(ToolAnnotations {
                    read_only_hint: Some(false),
                    destructive_hint: Some(true),
                    idempotent_hint: Some(false),
                    open_world_hint: Some(true),
                }),
            },
        ]
    }

    pub async fn handle_request(&self, req: JsonRpcRequest) -> JsonRpcResponse {
        self.handle_request_with_context(req, "stdio").await
    }

    pub async fn handle_request_with_context(
        &self,
        req: JsonRpcRequest,
        request_id: &str,
    ) -> JsonRpcResponse {
        let id = req.id.clone();
        match req.method.as_str() {
            "initialize" => {
                let requested_version = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str);
                let negotiated = match requested_version {
                    Some(PROTOCOL_LEGACY_SSE) => PROTOCOL_LEGACY_SSE,
                    _ => PROTOCOL_STREAMABLE_HTTP,
                };
                JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: Some(json!({
                        "protocolVersion": negotiated,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": "alexa-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    })),
                    error: None,
                }
            }
            "notifications/initialized" | "ping" => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(json!({})),
                error: None,
            },
            method if method.starts_with("notifications/") => {
                info!("Ignoring MCP notification: {method}");
                JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: Some(json!({})),
                    error: None,
                }
            }
            "tools/list" => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(json!({ "tools": self.get_tools() })),
                error: None,
            },
            "tools/call" => {
                let tool_name = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let start = Instant::now();
                let start_ns = now_unix_ns();
                let call_result = self.execute_tool_call(req.params).await;
                let end_ns = now_unix_ns();
                let duration = start.elapsed();
                let is_error = call_result.is_error == Some(true);
                let outcome = if is_error { "error" } else { "success" };

                self.metrics
                    .record_tool_call(&tool_name, !is_error, duration.as_secs_f64());
                info!(
                    event = "mcp_tool_call",
                    tool = %tool_name,
                    outcome = outcome,
                    duration_ms = duration.as_millis() as u64,
                    request_id = %request_id,
                    "Executed MCP tool call"
                );
                self.otlp_auditor.emit_tool_call_audit(ToolCallAudit {
                    tool_name,
                    outcome,
                    duration_ms: duration.as_millis() as u64,
                    start_time_ns: start_ns,
                    end_time_ns: end_ns,
                    protocol_version: PROTOCOL_STREAMABLE_HTTP.to_string(),
                    request_id: request_id.to_string(),
                    error_kind: if is_error {
                        Some("tool_error".to_string())
                    } else {
                        None
                    },
                });

                JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: Some(serde_json::to_value(call_result).unwrap_or_else(|_| json!({}))),
                    error: None,
                }
            }
            unknown => {
                warn!("Unknown MCP method requested: {unknown}");
                JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32601,
                        message: format!("Method not found: {unknown}"),
                        data: None,
                    }),
                }
            }
        }
    }

    async fn execute_tool_call(&self, params: Option<Value>) -> CallToolResult {
        let Some(params) = params else {
            return CallToolResult::error("Missing params in tools/call");
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return CallToolResult::error("Missing tool name in params");
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        info!("Executing tool call '{name}' with args: {arguments}");

        match name {
            "alexa_get_shopping_list" => {
                let status = arguments
                    .get("status")
                    .and_then(Value::as_str)
                    .map(ItemStatus::parse)
                    .unwrap_or(ItemStatus::All);
                match self.alexa_client.get_shopping_list().await {
                    Ok(list) => CallToolResult::json(&json!({
                        "list_id": list.list_id,
                        "status": status,
                        "total_count": list.total_count,
                        "active_count": list.active_count,
                        "completed_count": list.completed_count,
                        "items": list.filtered(status)
                    })),
                    Err(error) => CallToolResult::error(format!(
                        "Failed to read the Alexa shopping list: {error:?}"
                    )),
                }
            }
            "alexa_add_item" => match collect_items(&arguments) {
                Ok(items) if !items.is_empty() => {
                    let mut results = Vec::new();
                    let mut failures = 0;
                    for item in &items {
                        match self.alexa_client.add_item(item).await {
                            Ok(()) => results.push(json!({ "item": item, "success": true })),
                            Err(error) => {
                                failures += 1;
                                results.push(json!({ "item": item, "success": false, "error": format!("{error:?}") }));
                            }
                        }
                    }
                    let result = json!({
                        "success": failures == 0,
                        "added": items.len() - failures,
                        "failed": failures,
                        "details": results
                    });
                    if failures == 0 {
                        CallToolResult::json(&result)
                    } else {
                        let mut text = CallToolResult::json(&result);
                        text.is_error = Some(true);
                        text
                    }
                }
                Ok(_) => CallToolResult::error("Missing required parameter 'item' or 'items'"),
                Err(message) => CallToolResult::error(message),
            },
            "alexa_complete_item" => {
                let Some(item) = arguments.get("item").and_then(Value::as_str) else {
                    return CallToolResult::error("Missing required parameter 'item'");
                };
                let completed = arguments
                    .get("completed")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                match self.alexa_client.complete_item(item, completed).await {
                    Ok(updated) => CallToolResult::json(&json!({
                        "message": format!("{} '{}'", if completed { "Completed" } else { "Reopened" }, updated.value),
                        "item": updated
                    })),
                    Err(error) => {
                        CallToolResult::error(format!("Failed to update the item: {error:?}"))
                    }
                }
            }
            "alexa_delete_item" => {
                let Some(item) = arguments.get("item").and_then(Value::as_str) else {
                    return CallToolResult::error("Missing required parameter 'item'");
                };
                match self.alexa_client.delete_item(item).await {
                    Ok(deleted) => CallToolResult::json(&json!({
                        "message": format!("Deleted '{}'", deleted.value),
                        "item": deleted
                    })),
                    Err(error) => {
                        CallToolResult::error(format!("Failed to delete the item: {error:?}"))
                    }
                }
            }
            "alexa_announce" => {
                let Some(message) = arguments
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return CallToolResult::error("Missing required parameter 'message'");
                };
                let title = arguments.get("title").and_then(Value::as_str);
                let locale = arguments.get("locale").and_then(Value::as_str);
                match self.alexa_client.announce(message, title, locale).await {
                    Ok(()) => CallToolResult::json(&json!({
                        "success": true,
                        "message": message,
                        "title": title.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Alerte Iris"),
                        "locale": locale.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("fr-FR")
                    })),
                    Err(error) => {
                        CallToolResult::error(format!("Failed to send announcement: {error:?}"))
                    }
                }
            }
            "alexa_get_cookies" => {
                if !self.alexa_client.allow_cookie_export() {
                    return CallToolResult::error(
                        "Cookie export is disabled (set ALEXA_ALLOW_COOKIE_EXPORT=true to enable)",
                    );
                }
                let save = arguments
                    .get("save")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                match self.alexa_client.export_cookies(save).await {
                    Ok(export) => CallToolResult::json(&export),
                    Err(error) => CallToolResult::error(format!("Cookie export failed: {error:?}")),
                }
            }
            other => CallToolResult::error(format!("Tool '{other}' is not supported")),
        }
    }
}

/// Reads a single 'item' string or an 'items' array of strings.
fn collect_items(arguments: &Value) -> Result<Vec<String>, String> {
    let mut items = Vec::new();
    if let Some(item) = arguments.get("item").and_then(Value::as_str) {
        if !item.trim().is_empty() {
            items.push(item.trim().to_string());
        }
    }
    if let Some(array) = arguments.get("items").and_then(Value::as_array) {
        for entry in array {
            let Some(text) = entry.as_str() else {
                return Err("Parameter 'items' must only contain strings".to_string());
            };
            if !text.trim().is_empty() {
                items.push(text.trim().to_string());
            }
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::BrowserClient;
    use crate::config::AppConfig;

    fn test_handler(allow_cookie_export: bool) -> McpHandler {
        let mut config = AppConfig::from_env();
        config.allow_cookie_export = allow_cookie_export;
        let metrics = Arc::new(MetricsRegistry::new());
        let browser = BrowserClient::from_config(&config);
        let alexa = Arc::new(AlexaClient::new(config, browser, metrics.clone()));
        let auditor = Arc::new(OtlpAuditor::new(None, Vec::new(), "alexa-mcp".to_string()));
        McpHandler::new(alexa, metrics, auditor)
    }

    #[tokio::test]
    async fn tools_list_includes_alexa_announce_and_annotations() {
        let handler = test_handler(false);
        let resp = handler
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "tools/list".to_string(),
                params: None,
            })
            .await;
        let tools = resp.result.unwrap()["tools"].as_array().unwrap().clone();
        let get_list = tools
            .iter()
            .find(|t| t["name"] == "alexa_get_shopping_list")
            .unwrap();
        assert_eq!(get_list["annotations"]["readOnlyHint"], json!(true));

        let announce = tools
            .iter()
            .find(|t| t["name"] == "alexa_announce")
            .unwrap();
        assert_eq!(announce["annotations"]["destructiveHint"], json!(true));
        assert!(announce["inputSchema"]["properties"]["title"].is_object());
        assert!(announce["inputSchema"]["properties"]["locale"].is_object());

        let delete_item = tools
            .iter()
            .find(|t| t["name"] == "alexa_delete_item")
            .unwrap();
        assert_eq!(delete_item["annotations"]["destructiveHint"], json!(true));
    }

    #[tokio::test]
    async fn initialize_negotiates_streamable_http_and_legacy_versions() {
        let handler = test_handler(false);
        let resp_new = handler
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "initialize".to_string(),
                params: Some(json!({ "protocolVersion": "2025-03-26" })),
            })
            .await;
        assert_eq!(
            resp_new.result.unwrap()["protocolVersion"],
            json!("2025-03-26")
        );

        let resp_old = handler
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(2)),
                method: "initialize".to_string(),
                params: Some(json!({ "protocolVersion": "2024-11-05" })),
            })
            .await;
        assert_eq!(
            resp_old.result.unwrap()["protocolVersion"],
            json!("2024-11-05")
        );
    }

    #[tokio::test]
    async fn alexa_get_cookies_is_restricted_when_disabled() {
        let handler = test_handler(false);
        let resp = handler
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(3)),
                method: "tools/call".to_string(),
                params: Some(json!({
                    "name": "alexa_get_cookies",
                    "arguments": { "save": false }
                })),
            })
            .await;
        let result = resp.result.unwrap();
        assert_eq!(result["isError"], json!(true));
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("ALEXA_ALLOW_COOKIE_EXPORT"));
    }

    #[tokio::test]
    async fn alexa_announce_rejects_missing_message() {
        let handler = test_handler(false);
        let resp = handler
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(4)),
                method: "tools/call".to_string(),
                params: Some(json!({
                    "name": "alexa_announce",
                    "arguments": {}
                })),
            })
            .await;
        let result = resp.result.unwrap();
        assert_eq!(result["isError"], json!(true));
    }
}
