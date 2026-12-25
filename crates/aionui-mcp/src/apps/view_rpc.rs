//! View → host JSON-RPC dispatch.
//!
//! The renderer forwards each `postMessage` request here.  The dispatcher
//! validates the request against the view's binding (server, tool catalog,
//! open-link allowlist) and returns a JSON-RPC response plus an optional
//! [`McpAppUiAction`] the renderer must execute.  It never touches
//! conversation state directly.

use aionui_api_types::{McpAppHostContext, McpAppUiAction, McpAppsRpcRequest, McpAppsRpcResponse};
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::client::McpClient;
use crate::error::McpError;

use super::types::ViewSession;

/// JSON-RPC error codes used by the view dispatcher.
pub mod codes {
    /// The method is not supported by the P1 host.
    pub const METHOD_NOT_FOUND: i64 = -32601;
    /// The method parameters are invalid or target a disallowed resource.
    pub const INVALID_PARAMS: i64 = -32602;
    /// The upstream MCP server failed.
    pub const INTERNAL_ERROR: i64 = -32603;
    /// Host-specific: `ui/open-link` was denied by the allowlist.
    pub const OPEN_LINK_DENIED: i64 = -32001;
    /// Host-specific: the upstream MCP server timed out.
    pub const UPSTREAM_TIMEOUT: i64 = -32002;
    /// Host-specific: the tool mutates data and the user has not approved it.
    pub const CONFIRMATION_REQUIRED: i64 = -32003;
}

/// UI protocol revision returned when the view omits `protocolVersion`.
pub const DEFAULT_UI_PROTOCOL_VERSION: &str = "2026-07-28";

const HOST_NAME: &str = "AionUi";
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const RESOURCE_SCHEME_PREFIX: &str = "ui://";

/// One tool exposed to a view, with its read-only annotation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCatalogEntry {
    pub name: String,
    /// `annotations.readOnlyHint` from `tools/list`; `None` when unannotated.
    pub read_only: Option<bool>,
}

/// Everything the dispatcher needs, bound at view creation time.
pub struct ViewRpcContext<'a> {
    pub view: &'a ViewSession,
    pub client: &'a McpClient,
    pub host_context: Option<&'a McpAppHostContext>,
    pub tool_catalog: &'a [ToolCatalogEntry],
    /// Whether the renderer replayed this request after an explicit user
    /// approval of a mutating tool call.
    pub confirmed: bool,
}

/// Dispatch one view request.
///
/// Always returns a response envelope; method-level failures are encoded as
/// JSON-RPC errors so the view can surface them.
pub async fn dispatch(context: ViewRpcContext<'_>, request: McpAppsRpcRequest) -> McpAppsRpcResponse {
    let id = request.id.clone().unwrap_or(Value::Null);
    let params = request.params.as_ref();

    debug!(method = %request.method, view_id = %context.view.view_id, "dispatching MCP app view request");

    match request.method.as_str() {
        "ui/initialize" => {
            let protocol_version = params
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_UI_PROTOCOL_VERSION);
            McpAppsRpcResponse::ok(
                id,
                serde_json::json!({
                    "protocolVersion": protocol_version,
                    "hostInfo": {
                        "name": HOST_NAME,
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "hostCapabilities": {
                        "openLinks": {},
                        // Spec field (`McpUiHostCapabilities.message`): views gate
                        // `app.sendMessage` on it, so the old private `sendMessage`
                        // spelling made every view report "host cannot wake the agent".
                        "message": { "text": {} },
                        "updateModelContext": { "text": {}, "structuredContent": {} },
                        "serverTools": { "listChanged": true },
                        "serverResources": { "listChanged": true },
                    },
                    "hostContext": build_host_context(context.host_context),
                }),
            )
        }
        "ui/notifications/initialized" => McpAppsRpcResponse::ok(id, serde_json::json!({})),
        "ui/notifications/size-changed" => match extract_height(params) {
            Ok(height) => {
                McpAppsRpcResponse::ok(id, serde_json::json!({})).with_action(McpAppUiAction::Resize { height })
            }
            Err(message) => McpAppsRpcResponse::error(id, codes::INVALID_PARAMS, message),
        },
        "ui/open-link" => {
            let url = params
                .and_then(|params| params.get("url"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            match validate_open_link(url, context.view.domain.as_deref()) {
                Ok(()) => {
                    info!(view_id = %context.view.view_id, url, "MCP app open-link");
                    McpAppsRpcResponse::ok(id, serde_json::json!({}))
                        .with_action(McpAppUiAction::OpenLink { url: url.to_owned() })
                }
                Err(reason) => {
                    warn!(view_id = %context.view.view_id, url, %reason, "MCP app open-link denied");
                    McpAppsRpcResponse::error(id, codes::OPEN_LINK_DENIED, reason)
                }
            }
        }
        "ui/message" => match extract_message_text(params) {
            Ok(text) => {
                McpAppsRpcResponse::ok(id, serde_json::json!({})).with_action(McpAppUiAction::SendMessage { text })
            }
            Err(message) => McpAppsRpcResponse::error(id, codes::INVALID_PARAMS, message),
        },
        "ui/request-display-mode" => match extract_display_mode(params) {
            Ok(mode) => {
                info!(view_id = %context.view.view_id, mode, "MCP app display mode requested");
                McpAppsRpcResponse::ok(id, serde_json::json!({ "displayMode": mode }))
                    .with_action(McpAppUiAction::SetDisplayMode { mode: mode.to_owned() })
            }
            Err(message) => McpAppsRpcResponse::error(id, codes::INVALID_PARAMS, message),
        },
        "ui/update-model-context" => match extract_model_context(params) {
            Ok((text, structured)) => {
                debug!(view_id = %context.view.view_id, "MCP app updated the model context");
                McpAppsRpcResponse::ok(id, serde_json::json!({}))
                    .with_action(McpAppUiAction::UpdateModelContext { text, structured })
            }
            Err(message) => McpAppsRpcResponse::error(id, codes::INVALID_PARAMS, message),
        },
        "tools/call" => {
            let Some(name) = params
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return McpAppsRpcResponse::error(id, codes::INVALID_PARAMS, "tools/call requires a tool name");
            };
            let Some(entry) = tool_catalog_entry(context.tool_catalog, &name) else {
                warn!(
                    view_id = %context.view.view_id,
                    tool = %name,
                    "MCP app tool call denied: not in the view catalog"
                );
                return McpAppsRpcResponse::error(
                    id,
                    codes::INVALID_PARAMS,
                    format!("tool '{name}' is not in this view's catalog"),
                );
            };
            if requires_confirmation(entry) && !context.confirmed {
                info!(
                    view_id = %context.view.view_id,
                    tool = %name,
                    "MCP app mutating tool call requires user confirmation"
                );
                return McpAppsRpcResponse::error(
                    id,
                    codes::CONFIRMATION_REQUIRED,
                    format!("tool '{name}' modifies data and requires user confirmation"),
                );
            }
            info!(view_id = %context.view.view_id, tool = %name, "MCP app tool call");
            forward_upstream(context.client, id, "tools/call", params.cloned()).await
        }
        "resources/read" => {
            let Some(uri) = params.and_then(|params| params.get("uri")).and_then(Value::as_str) else {
                return McpAppsRpcResponse::error(id, codes::INVALID_PARAMS, "resources/read requires a uri");
            };
            if !uri.starts_with(RESOURCE_SCHEME_PREFIX) {
                warn!(
                    view_id = %context.view.view_id,
                    uri,
                    "MCP app resource read denied: unsupported scheme"
                );
                return McpAppsRpcResponse::error(
                    id,
                    codes::INVALID_PARAMS,
                    format!("resource scheme is not allowed: {uri}"),
                );
            }
            debug!(view_id = %context.view.view_id, uri, "MCP app resource read");
            forward_upstream(
                context.client,
                id,
                "resources/read",
                Some(serde_json::json!({ "uri": uri })),
            )
            .await
        }
        "ping" => McpAppsRpcResponse::ok(id, serde_json::json!({})),
        other => McpAppsRpcResponse::error(id, codes::METHOD_NOT_FOUND, format!("method not found: {other}")),
    }
}

async fn forward_upstream(client: &McpClient, id: Value, method: &str, params: Option<Value>) -> McpAppsRpcResponse {
    match client.request(method, params).await {
        Ok(result) => McpAppsRpcResponse::ok(id, result),
        Err(error) => {
            let mut response = McpAppsRpcResponse::error(id, codes::INTERNAL_ERROR, error.to_string());
            if let Some(rpc_error) = response.error.as_mut() {
                rpc_error.data = Some(serde_json::json!({ "code": upstream_error_code(&error) }));
            }
            response
        }
    }
}

/// Map an upstream failure onto a JSON-RPC `data.code`.
fn upstream_error_code(error: &McpError) -> i64 {
    match error {
        McpError::Rpc { code, .. } => *code,
        McpError::UpstreamTimeout(_) => codes::UPSTREAM_TIMEOUT,
        _ => codes::INTERNAL_ERROR,
    }
}

/// Find a tool in the view's catalog.
fn tool_catalog_entry<'a>(catalog: &'a [ToolCatalogEntry], name: &str) -> Option<&'a ToolCatalogEntry> {
    catalog.iter().find(|entry| entry.name == name)
}

/// Whether a tool call needs explicit user confirmation.
///
/// Only tools the server marks `annotations.readOnlyHint: false` mutate
/// state; unannotated tools keep P1's read-only treatment for compatibility.
fn requires_confirmation(entry: &ToolCatalogEntry) -> bool {
    entry.read_only == Some(false)
}

/// Validate `ui/open-link` against the P1 allowlist.
///
/// Only `https` URLs on the app's declared domain are allowed; URLs with
/// embedded credentials and local/private hosts are always denied.
pub fn validate_open_link(url: &str, domain: Option<&str>) -> Result<(), String> {
    if url.is_empty() {
        return Err("ui/open-link requires a url".to_owned());
    }
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid URL: {error}"))?;
    if parsed.scheme() != "https" {
        return Err(format!("scheme '{}' is not allowed; only https", parsed.scheme()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".to_owned());
    }
    let host = parsed.host_str().ok_or_else(|| "URL has no host".to_owned())?;
    let Some(domain) = domain else {
        return Err("the app did not declare a domain; open-link is denied".to_owned());
    };
    if !host.eq_ignore_ascii_case(domain) {
        return Err(format!("host '{host}' does not match the app domain '{domain}'"));
    }
    if is_private_host(host) {
        return Err(format!("host '{host}' is a local or private address"));
    }
    Ok(())
}

fn is_private_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // `Url::host_str` keeps IPv6 brackets; `IpAddr` parsing does not.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => false,
    }
}

/// Build the host context echoed by `ui/initialize`.
fn build_host_context(context: Option<&McpAppHostContext>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "theme".into(),
        Value::String(
            context
                .and_then(|context| context.theme.clone())
                .unwrap_or_else(|| "light".to_owned()),
        ),
    );
    map.insert(
        "displayMode".into(),
        Value::String(
            context
                .and_then(|context| context.display_mode.clone())
                .unwrap_or_else(|| "inline".to_owned()),
        ),
    );
    if let Some(locale) = context.and_then(|context| context.locale.clone()) {
        map.insert("locale".into(), Value::String(locale));
    }
    if let Some(timezone) = context.and_then(|context| context.timezone.clone()) {
        map.insert("timezone".into(), Value::String(timezone));
    }
    if let Some(dimensions) = context.and_then(|context| context.container_dimensions.clone()) {
        map.insert("containerDimensions".into(), dimensions);
    }
    Value::Object(map)
}

/// Extract the text of a `ui/message` request.
fn extract_message_text(params: Option<&Value>) -> Result<String, String> {
    let content = params
        .and_then(|params| params.get("content"))
        .ok_or_else(|| "ui/message requires content".to_owned())?;
    let text = extract_content_text(content);
    if text.is_empty() {
        return Err("ui/message carries no text content".to_owned());
    }
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(format!("ui/message exceeds the {MAX_MESSAGE_BYTES} byte limit"));
    }
    Ok(text)
}

/// Display modes a view may request (`ui/request-display-mode`).
const DISPLAY_MODES: &[&str] = &["inline", "fullscreen", "pip"];

/// Extract `ui/request-display-mode`'s mode.
fn extract_display_mode(params: Option<&Value>) -> Result<&'static str, String> {
    let mode = params
        .and_then(|params| params.get("displayMode"))
        .and_then(Value::as_str)
        .ok_or_else(|| "request-display-mode requires a displayMode".to_owned())?;
    DISPLAY_MODES
        .iter()
        .find(|candidate| **candidate == mode)
        .copied()
        .ok_or_else(|| format!("unsupported display mode '{mode}'"))
}

/// Extract `ui/update-model-context`'s text and structured payload.
///
/// At least one of `content` (text blocks, same shapes as `ui/message`) or
/// `structuredContent` must be present.
fn extract_model_context(params: Option<&Value>) -> Result<(Option<String>, Option<Value>), String> {
    let text = params
        .and_then(|params| params.get("content"))
        .map(extract_content_text)
        .filter(|text| !text.is_empty());
    let structured = params.and_then(|params| params.get("structuredContent")).cloned();
    if text.is_none() && structured.is_none() {
        return Err("update-model-context requires content or structuredContent".to_owned());
    }
    if text.as_ref().is_some_and(|text| text.len() > MAX_MESSAGE_BYTES) {
        return Err(format!("model context exceeds the {MAX_MESSAGE_BYTES} byte limit"));
    }
    Ok((text, structured))
}

/// Flatten MCP content blocks into plain text.
fn extract_content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) => content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

/// Extract the height of a `ui/notifications/size-changed` request.
fn extract_height(params: Option<&Value>) -> Result<u32, String> {
    let height = params
        .and_then(|params| params.get("height"))
        .and_then(Value::as_f64)
        .ok_or_else(|| "size-changed requires a numeric height".to_owned())?;
    if !height.is_finite() || height < 0.0 {
        return Err("size-changed height must be a non-negative number".to_owned());
    }
    Ok(height.min(f64::from(u32::MAX)) as u32)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // -- open-link allowlist ----------------------------------------------

    #[test]
    fn open_link_allows_matching_https_domain() {
        assert!(validate_open_link("https://demo.example.com/docs?q=1#top", Some("demo.example.com")).is_ok());
        assert!(validate_open_link("https://DEMO.example.com/", Some("demo.example.com")).is_ok());
    }

    #[test]
    fn open_link_denies_non_https_schemes() {
        for url in [
            "http://demo.example.com",
            "javascript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_open_link(url, Some("demo.example.com")).is_err(),
                "{url} should be denied"
            );
        }
    }

    #[test]
    fn open_link_denies_domain_mismatch() {
        let error = validate_open_link("https://evil.example.com/", Some("demo.example.com")).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
    }

    #[test]
    fn open_link_denies_without_declared_domain() {
        let error = validate_open_link("https://demo.example.com/", None).unwrap_err();
        assert!(error.contains("did not declare a domain"), "{error}");
    }

    #[test]
    fn open_link_denies_credentials() {
        let error = validate_open_link("https://user:pass@demo.example.com/", Some("demo.example.com")).unwrap_err();
        assert!(error.contains("credentials"), "{error}");
    }

    #[test]
    fn open_link_denies_private_hosts() {
        for domain in [
            "localhost",
            "127.0.0.1",
            "192.168.1.10",
            "10.0.0.1",
            "169.254.169.254",
            "[::1]",
        ] {
            let url = format!("https://{domain}/");
            assert!(
                validate_open_link(&url, Some(domain)).is_err(),
                "{domain} should be denied"
            );
        }
    }

    #[test]
    fn open_link_denies_empty_url() {
        assert!(validate_open_link("", Some("demo.example.com")).is_err());
    }

    // -- ui/message --------------------------------------------------------

    #[test]
    fn message_accepts_text_content() {
        assert_eq!(extract_message_text(Some(&json!({ "content": "hi" }))).unwrap(), "hi");
        assert_eq!(
            extract_message_text(Some(&json!({ "content": { "type": "text", "text": "hello" } }))).unwrap(),
            "hello"
        );
        assert_eq!(
            extract_message_text(Some(&json!({
                "content": [
                    { "type": "text", "text": "line 1" },
                    { "type": "text", "text": "line 2" }
                ]
            })))
            .unwrap(),
            "line 1\nline 2"
        );
    }

    #[test]
    fn message_rejects_empty_or_missing_content() {
        assert!(extract_message_text(None).is_err());
        assert!(extract_message_text(Some(&json!({}))).is_err());
        assert!(extract_message_text(Some(&json!({ "content": "   " }))).is_ok_and(|text| text == "   "));
        assert!(extract_message_text(Some(&json!({ "content": [] }))).is_err());
    }

    #[test]
    fn message_rejects_oversized_content() {
        let oversized = "x".repeat(MAX_MESSAGE_BYTES + 1);
        let error = extract_message_text(Some(&json!({ "content": oversized }))).unwrap_err();
        assert!(error.contains("limit"), "{error}");
    }

    // -- size-changed ------------------------------------------------------

    #[test]
    fn size_changed_extracts_height() {
        assert_eq!(extract_height(Some(&json!({ "height": 320 }))).unwrap(), 320);
        assert_eq!(extract_height(Some(&json!({ "height": 320.7 }))).unwrap(), 320);
    }

    #[test]
    fn size_changed_rejects_invalid_height() {
        assert!(extract_height(None).is_err());
        assert!(extract_height(Some(&json!({}))).is_err());
        assert!(extract_height(Some(&json!({ "height": -1 }))).is_err());
        assert!(extract_height(Some(&json!({ "height": "tall" }))).is_err());
    }

    // -- display mode ------------------------------------------------------

    #[test]
    fn display_mode_accepts_known_modes() {
        assert_eq!(
            extract_display_mode(Some(&json!({ "displayMode": "inline" }))).unwrap(),
            "inline"
        );
        assert_eq!(
            extract_display_mode(Some(&json!({ "displayMode": "fullscreen" }))).unwrap(),
            "fullscreen"
        );
        assert_eq!(
            extract_display_mode(Some(&json!({ "displayMode": "pip" }))).unwrap(),
            "pip"
        );
    }

    #[test]
    fn display_mode_rejects_unknown_or_missing() {
        assert!(extract_display_mode(None).is_err());
        assert!(extract_display_mode(Some(&json!({}))).is_err());
        assert!(extract_display_mode(Some(&json!({ "displayMode": "overlay" }))).is_err());
    }

    // -- model context -----------------------------------------------------

    #[test]
    fn model_context_accepts_text_blocks() {
        let (text, structured) =
            extract_model_context(Some(&json!({ "content": [{ "type": "text", "text": "ctx" }] }))).unwrap();
        assert_eq!(text.as_deref(), Some("ctx"));
        assert!(structured.is_none());
    }

    #[test]
    fn model_context_accepts_structured_payload() {
        let (text, structured) =
            extract_model_context(Some(&json!({ "structuredContent": { "selected": [1, 2] } }))).unwrap();
        assert!(text.is_none());
        assert_eq!(structured.unwrap()["selected"], json!([1, 2]));
    }

    #[test]
    fn model_context_rejects_empty_payload() {
        assert!(extract_model_context(None).is_err());
        assert!(extract_model_context(Some(&json!({}))).is_err());
        assert!(extract_model_context(Some(&json!({ "content": [] }))).is_err());
    }

    // -- host context ------------------------------------------------------

    #[test]
    fn host_context_defaults_to_light_inline() {
        let context = build_host_context(None);
        assert_eq!(context["theme"], "light");
        assert_eq!(context["displayMode"], "inline");
        assert!(context.get("locale").is_none());
    }

    #[test]
    fn host_context_echoes_renderer_values() {
        let context = McpAppHostContext {
            theme: Some("dark".into()),
            display_mode: Some("pip".into()),
            locale: Some("zh-CN".into()),
            timezone: Some("Asia/Shanghai".into()),
            container_dimensions: Some(json!({ "width": 640, "height": 480 })),
        };
        let value = build_host_context(Some(&context));
        assert_eq!(value["theme"], "dark");
        assert_eq!(value["displayMode"], "pip");
        assert_eq!(value["locale"], "zh-CN");
        assert_eq!(value["timezone"], "Asia/Shanghai");
        assert_eq!(value["containerDimensions"]["height"], 480);
    }

    // -- catalog enforcement ----------------------------------------------

    #[test]
    fn catalog_lookup_requires_membership() {
        let catalog = vec![ToolCatalogEntry {
            name: "search".into(),
            read_only: Some(true),
        }];
        assert!(tool_catalog_entry(&catalog, "search").is_some());
        assert!(tool_catalog_entry(&catalog, "not_listed").is_none());
    }

    #[test]
    fn only_explicitly_mutating_tools_require_confirmation() {
        let mutating = ToolCatalogEntry {
            name: "delete_everything".into(),
            read_only: Some(false),
        };
        let read_only = ToolCatalogEntry {
            name: "search".into(),
            read_only: Some(true),
        };
        let unannotated = ToolCatalogEntry {
            name: "unannotated".into(),
            read_only: None,
        };
        assert!(requires_confirmation(&mutating));
        assert!(!requires_confirmation(&read_only));
        assert!(!requires_confirmation(&unannotated));
    }

    // -- upstream error mapping -------------------------------------------

    #[test]
    fn upstream_rpc_codes_are_preserved() {
        assert_eq!(
            upstream_error_code(&McpError::Rpc {
                code: -32602,
                message: "bad".into(),
                data: None
            }),
            -32602
        );
        assert_eq!(
            upstream_error_code(&McpError::UpstreamTimeout("tools/call".into())),
            codes::UPSTREAM_TIMEOUT
        );
        assert_eq!(
            upstream_error_code(&McpError::ConnectionFailed("down".into())),
            codes::INTERNAL_ERROR
        );
    }
}
