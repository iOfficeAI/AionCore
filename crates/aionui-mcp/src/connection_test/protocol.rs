// Protocol types, helpers, and message builders for MCP connection testing.
//
// This module implements the minimal JSON-RPC 2.0 subset needed for the
// MCP handshake: initialize → initialized → tools/list.  The wire types and
// transport helpers are shared with the long-lived MCP Apps client and live
// in [`crate::wire`].

use aionui_api_types::{McpAuthMethod, McpConnectionTestErrorCode, McpConnectionTestResult, McpToolResponse};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub(super) use crate::wire::{
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, SseEvent, build_http_headers,
    parse_http_response, read_sse_events, wait_for_endpoint, wait_for_jsonrpc_response,
};

use std::time::Duration;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const PROTOCOL_VERSION: &str = "2024-11-05";
const CLIENT_NAME: &str = "aionui-mcp-test";
const CLIENT_VERSION: &str = "1.0.0";

// ---------------------------------------------------------------------------
// Stdio protocol helpers
// ---------------------------------------------------------------------------

/// Run the MCP protocol handshake over stdio (newline-delimited JSON-RPC).
pub(super) async fn run_stdio_protocol(
    mut stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
) -> McpConnectionTestResult {
    let mut reader = BufReader::new(stdout);

    // 1. initialize
    if let Err(e) = write_jsonrpc_line(&mut stdin, &build_initialize_request(1)).await {
        return error_result(
            McpConnectionTestErrorCode::ProtocolError,
            format!("Failed to send initialize: {e}"),
            Some(serde_json::json!({ "transport": "stdio", "stage": "initialize_send" })),
        );
    }
    let init_resp = match read_jsonrpc_response(&mut reader).await {
        Ok(r) => r,
        Err(e) => {
            return error_result(
                McpConnectionTestErrorCode::ProtocolError,
                format!("initialize response: {e}"),
                Some(serde_json::json!({ "transport": "stdio", "stage": "initialize_response" })),
            );
        }
    };
    if let Some(err) = init_resp.error {
        return rpc_error_result("initialize", &err);
    }

    // 2. initialized notification
    if let Err(e) = write_jsonrpc_line(&mut stdin, &build_initialized_notification()).await {
        return error_result(
            McpConnectionTestErrorCode::ProtocolError,
            format!("Failed to send initialized: {e}"),
            Some(serde_json::json!({ "transport": "stdio", "stage": "initialized_send" })),
        );
    }

    // 3. tools/list
    if let Err(e) = write_jsonrpc_line(&mut stdin, &build_tools_list_request(2)).await {
        return error_result(
            McpConnectionTestErrorCode::ProtocolError,
            format!("Failed to send tools/list: {e}"),
            Some(serde_json::json!({ "transport": "stdio", "stage": "tools_list_send" })),
        );
    }
    let tools_resp = match read_jsonrpc_response(&mut reader).await {
        Ok(r) => r,
        Err(e) => {
            return error_result(
                McpConnectionTestErrorCode::ProtocolError,
                format!("tools/list response: {e}"),
                Some(serde_json::json!({ "transport": "stdio", "stage": "tools_list_response" })),
            );
        }
    };
    if let Some(err) = tools_resp.error {
        return rpc_error_result("tools/list", &err);
    }

    success_result(tools_resp.result)
}

/// Write a JSON-RPC message as a newline-delimited line to stdin.
async fn write_jsonrpc_line<T: serde::Serialize>(
    stdin: &mut tokio::process::ChildStdin,
    msg: &T,
) -> std::io::Result<()> {
    let json = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    stdin.write_all(json.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

/// Read the next JSON-RPC response from stdout.
///
/// Skips server notifications (messages without an `id` field) and
/// non-JSON lines (e.g. logging output).
async fn read_jsonrpc_response(reader: &mut BufReader<tokio::process::ChildStdout>) -> Result<JsonRpcResponse, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("I/O error: {e}"))?;
        if n == 0 {
            return Err("Server closed stdout before responding".into());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(trimmed)
            && resp.id.is_some()
        {
            return Ok(resp);
        }
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC message builders
// ---------------------------------------------------------------------------

pub(super) fn build_initialize_request(id: u64) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: "2.0",
        id,
        method: "initialize".into(),
        params: Some(serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": CLIENT_NAME,
                "version": CLIENT_VERSION
            }
        })),
    }
}

pub(super) fn build_initialized_notification() -> JsonRpcNotification {
    JsonRpcNotification {
        jsonrpc: "2.0",
        method: "notifications/initialized".into(),
        params: None,
    }
}

pub(super) fn build_tools_list_request(id: u64) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: "2.0",
        id,
        method: "tools/list".into(),
        params: None,
    }
}

// ---------------------------------------------------------------------------
// Result builders
// ---------------------------------------------------------------------------

pub(super) fn success_result(tools_value: Option<serde_json::Value>) -> McpConnectionTestResult {
    let tools = tools_value
        .and_then(|v| serde_json::from_value::<ToolsListResult>(v).ok())
        .map(|r| {
            r.tools
                .into_iter()
                .map(|t| McpToolResponse {
                    name: t.name,
                    description: t.description,
                    input_schema: t.input_schema,
                    meta: t.meta,
                })
                .collect()
        })
        .unwrap_or_default();

    McpConnectionTestResult {
        success: true,
        tools: Some(tools),
        error: None,
        code: None,
        details: None,
        needs_auth: None,
        auth_method: None,
        www_authenticate: None,
    }
}

#[derive(serde::Deserialize)]
struct ToolsListResult {
    tools: Vec<McpToolInfo>,
}

#[derive(serde::Deserialize)]
struct McpToolInfo {
    name: String,
    description: Option<String>,
    #[serde(rename = "inputSchema")]
    input_schema: Option<serde_json::Value>,
    /// Opaque tool metadata. MCP Apps advertise their view through
    /// `_meta.ui.resourceUri`; keep it unparsed here.
    #[serde(rename = "_meta", default)]
    meta: Option<serde_json::Value>,
}

pub(super) fn error_result(
    code: McpConnectionTestErrorCode,
    msg: String,
    details: Option<serde_json::Value>,
) -> McpConnectionTestResult {
    McpConnectionTestResult {
        success: false,
        tools: None,
        error: Some(msg),
        code: Some(code),
        details,
        needs_auth: None,
        auth_method: None,
        www_authenticate: None,
    }
}

pub(super) fn timeout_result(duration: Duration) -> McpConnectionTestResult {
    error_result(
        McpConnectionTestErrorCode::Timeout,
        format!("Connection test timed out after {}s", duration.as_secs()),
        Some(serde_json::json!({ "timeout_seconds": duration.as_secs() })),
    )
}

pub(super) fn spawn_error_result(command: &str, error: &std::io::Error) -> McpConnectionTestResult {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            let runtime = missing_command_runtime(command);
            error_result(
                McpConnectionTestErrorCode::CommandNotFound,
                command_not_found_message(command),
                Some(serde_json::json!({
                    "command": command,
                    "runtime": runtime,
                })),
            )
        }
        std::io::ErrorKind::PermissionDenied => error_result(
            McpConnectionTestErrorCode::CommandPermissionDenied,
            format!("Permission denied: {command}"),
            Some(serde_json::json!({ "command": command })),
        ),
        _ => error_result(
            McpConnectionTestErrorCode::CommandStartFailed,
            format!("Failed to start '{command}': {error}"),
            Some(serde_json::json!({
                "command": command,
                "io_error": error.to_string(),
            })),
        ),
    }
}

fn command_basename(command: &str) -> String {
    let mut command_name = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat"] {
        if let Some(stripped) = command_name.strip_suffix(suffix) {
            command_name = stripped.to_owned();
            break;
        }
    }
    command_name
}

fn missing_command_runtime(command: &str) -> &'static str {
    let command_name = command_basename(command);
    match command_name.as_str() {
        "npx" | "npm" | "node" | "pnpx" => "node",
        "bun" | "bunx" => "bun",
        "uv" | "uvx" => "uv",
        "python" | "python3" => "python",
        "deno" => "deno",
        _ => "generic",
    }
}

fn command_not_found_message(command: &str) -> String {
    match missing_command_runtime(command) {
        "node" => format!(
            "Command not found: {command}. AionCore usually provisions its managed Node runtime automatically. Retry the connection test, check backend logs if it still fails, or configure this MCP server to use an absolute command path."
        ),
        "bun" => format!(
            "Command not found: {command}. Install Bun (which includes bun/bunx), then restart AionUI or configure this MCP server to use an absolute command path."
        ),
        "uv" => format!(
            "Command not found: {command}. Install uv, then restart AionUI or configure this MCP server to use an absolute command path."
        ),
        "python" => format!(
            "Command not found: {command}. Install Python, then restart AionUI or configure this MCP server to use an absolute command path."
        ),
        "deno" => format!(
            "Command not found: {command}. Install Deno, then restart AionUI or configure this MCP server to use an absolute command path."
        ),
        _ => format!(
            "Command not found: {command}. Install the command or configure this MCP server to use an absolute command path."
        ),
    }
}

pub(super) fn rpc_error_result(method: &str, err: &JsonRpcError) -> McpConnectionTestResult {
    error_result(
        McpConnectionTestErrorCode::RpcError,
        format!("{method} error: {} (code {})", err.message, err.code),
        Some(serde_json::json!({
            "method": method,
            "rpc_code": err.code,
        })),
    )
}

pub(super) fn auth_result(headers: &reqwest::header::HeaderMap) -> McpConnectionTestResult {
    let www_authenticate = headers
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let auth_method = www_authenticate.as_deref().map(detect_auth_method);

    McpConnectionTestResult {
        success: false,
        tools: None,
        error: None,
        code: None,
        details: None,
        needs_auth: Some(true),
        auth_method,
        www_authenticate,
    }
}

fn detect_auth_method(www_authenticate: &str) -> McpAuthMethod {
    let lower = www_authenticate.to_lowercase();
    if lower.contains("bearer") || lower.contains("oauth") {
        McpAuthMethod::Oauth
    } else {
        McpAuthMethod::Basic
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Auth detection ---------------------------------------------------

    #[test]
    fn detect_bearer_as_oauth() {
        assert!(matches!(
            detect_auth_method("Bearer realm=\"mcp\""),
            McpAuthMethod::Oauth
        ));
    }

    #[test]
    fn detect_oauth_keyword() {
        assert!(matches!(
            detect_auth_method("OAuth realm=\"mcp\""),
            McpAuthMethod::Oauth
        ));
    }

    #[test]
    fn detect_basic_auth() {
        assert!(matches!(
            detect_auth_method("Basic realm=\"mcp\""),
            McpAuthMethod::Basic
        ));
    }

    // -- Result builders --------------------------------------------------

    #[test]
    fn success_result_with_tools() {
        let tools_json = serde_json::json!({
            "tools": [
                { "name": "read_file", "description": "Read a file" },
                { "name": "write_file" }
            ]
        });
        let result = success_result(Some(tools_json));
        assert!(result.success);
        let tools = result.tools.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "read_file");
        assert_eq!(tools[0].description.as_deref(), Some("Read a file"));
        assert!(tools[1].description.is_none());
    }

    #[test]
    fn success_result_preserves_meta() {
        let tools_json = serde_json::json!({
            "tools": [{
                "name": "render_demo",
                "_meta": { "ui": { "resourceUri": "ui://demo/app.html" } }
            }]
        });
        let result = success_result(Some(tools_json));
        let tools = result.tools.unwrap();
        assert_eq!(
            tools[0].meta.as_ref().unwrap()["ui"]["resourceUri"],
            "ui://demo/app.html"
        );
    }

    #[test]
    fn success_result_empty_tools() {
        let tools_json = serde_json::json!({ "tools": [] });
        let result = success_result(Some(tools_json));
        assert!(result.success);
        assert!(result.tools.unwrap().is_empty());
    }

    #[test]
    fn success_result_none_gives_empty_tools() {
        let result = success_result(None);
        assert!(result.success);
        assert!(result.tools.unwrap().is_empty());
    }

    #[test]
    fn success_result_malformed_gives_empty_tools() {
        let result = success_result(Some(serde_json::json!("not an object")));
        assert!(result.success);
        assert!(result.tools.unwrap().is_empty());
    }

    #[test]
    fn error_result_fields() {
        let result = error_result(
            McpConnectionTestErrorCode::ProtocolError,
            "something broke".into(),
            Some(serde_json::json!({ "stage": "initialize" })),
        );
        assert!(!result.success);
        assert_eq!(result.error.as_deref(), Some("something broke"));
        assert_eq!(result.code, Some(McpConnectionTestErrorCode::ProtocolError));
        assert_eq!(result.details.unwrap()["stage"], "initialize");
        assert!(result.tools.is_none());
        assert!(result.needs_auth.is_none());
    }

    #[test]
    fn timeout_result_message() {
        let result = timeout_result(Duration::from_secs(30));
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap().contains("30s"));
        assert_eq!(result.code, Some(McpConnectionTestErrorCode::Timeout));
    }

    #[test]
    fn spawn_error_not_found() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let result = spawn_error_result("npx", &err);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("Command not found: npx"));
        assert!(error.contains("managed Node runtime"));
        assert!(error.contains("absolute command path"));
        assert_eq!(result.code, Some(McpConnectionTestErrorCode::CommandNotFound));
        assert_eq!(result.details.as_ref().unwrap()["runtime"], "node");
    }

    #[test]
    fn spawn_error_not_found_generic_command() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let result = spawn_error_result("missing-mcp", &err);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("Command not found: missing-mcp"));
        assert!(error.contains("Install the command"));
        assert!(error.contains("absolute command path"));
        assert_eq!(result.details.as_ref().unwrap()["runtime"], "generic");
    }

    #[test]
    fn spawn_error_not_found_bun_command() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let result = spawn_error_result("bunx", &err);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("Command not found: bunx"));
        assert!(error.contains("Install Bun"));
        assert_eq!(result.details.as_ref().unwrap()["runtime"], "bun");
    }

    #[test]
    fn spawn_error_not_found_uv_command() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let result = spawn_error_result("uvx", &err);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("Command not found: uvx"));
        assert!(error.contains("Install uv"));
        assert_eq!(result.details.as_ref().unwrap()["runtime"], "uv");
    }

    #[test]
    fn spawn_error_not_found_python_command() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let result = spawn_error_result("python3", &err);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("Command not found: python3"));
        assert!(error.contains("Install Python"));
        assert_eq!(result.details.as_ref().unwrap()["runtime"], "python");
    }

    #[test]
    fn spawn_error_not_found_deno_command() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "not found");
        let result = spawn_error_result("deno", &err);
        let error = result.error.as_deref().unwrap();
        assert!(error.contains("Command not found: deno"));
        assert!(error.contains("Install Deno"));
        assert_eq!(result.details.as_ref().unwrap()["runtime"], "deno");
    }

    #[test]
    fn spawn_error_permission_denied() {
        let err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let result = spawn_error_result("./script.sh", &err);
        assert!(result.error.as_deref().unwrap().contains("Permission denied"));
        assert_eq!(result.code, Some(McpConnectionTestErrorCode::CommandPermissionDenied));
    }

    #[test]
    fn spawn_error_other() {
        let err = std::io::Error::other("broken pipe");
        let result = spawn_error_result("cmd", &err);
        assert!(result.error.as_deref().unwrap().contains("Failed to start"));
        assert_eq!(result.code, Some(McpConnectionTestErrorCode::CommandStartFailed));
    }

    #[test]
    fn auth_result_with_bearer() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("www-authenticate", "Bearer realm=\"mcp\"".parse().unwrap());
        let result = auth_result(&headers);
        assert!(!result.success);
        assert_eq!(result.needs_auth, Some(true));
        assert!(matches!(result.auth_method, Some(McpAuthMethod::Oauth)));
        assert!(result.www_authenticate.is_some());
        assert!(result.code.is_none());
    }

    #[test]
    fn auth_result_without_www_authenticate() {
        let headers = reqwest::header::HeaderMap::new();
        let result = auth_result(&headers);
        assert_eq!(result.needs_auth, Some(true));
        assert!(result.auth_method.is_none());
        assert!(result.www_authenticate.is_none());
    }

    // -- JSON-RPC builders ------------------------------------------------

    #[test]
    fn initialize_request_structure() {
        let req = build_initialize_request(1);
        assert_eq!(req.jsonrpc, "2.0");
        assert_eq!(req.id, 1);
        assert_eq!(req.method, "initialize");
        let params = req.params.unwrap();
        assert_eq!(params["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(params["clientInfo"]["name"], CLIENT_NAME);
    }

    #[test]
    fn initialized_notification_structure() {
        let n = build_initialized_notification();
        assert_eq!(n.jsonrpc, "2.0");
        assert_eq!(n.method, "notifications/initialized");
    }

    #[test]
    fn tools_list_request_structure() {
        let req = build_tools_list_request(2);
        assert_eq!(req.id, 2);
        assert_eq!(req.method, "tools/list");
        assert!(req.params.is_none());
    }
}
