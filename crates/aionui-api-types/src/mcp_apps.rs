//! MCP Apps host DTOs.
//!
//! Wire contract between AionCore and the renderer's iframe host: the app
//! catalog, view lifecycle, view JSON-RPC envelope, and `ui://` resources.
//! Rendering and side effects (opening links, inserting composer text) stay in
//! the renderer; Core owns the MCP connection and all validation.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// App catalog
// ---------------------------------------------------------------------------

/// A tool that renders an MCP App view.
///
/// Built from `tools/list` entries whose `_meta.ui.resourceUri` points at a
/// `ui://` resource.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpAppDescriptor {
    pub server_id: String,
    pub server_name: String,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "resourceUri")]
    pub resource_uri: String,
    #[serde(rename = "prefersBorder", default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
    /// Host allowlist for `ui/open-link`, when the app declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

// ---------------------------------------------------------------------------
// View lifecycle
// ---------------------------------------------------------------------------

/// Request body for `POST /api/mcp/apps/view`.
///
/// At least one of `tool_name` / `resource_uri` must be present.
#[derive(Debug, Clone, Deserialize)]
pub struct OpenMcpAppViewRequest {
    pub server_id: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default, rename = "resourceUri")]
    pub resource_uri: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default, rename = "hostContext")]
    pub host_context: Option<McpAppHostContext>,
}

/// Response body for `POST /api/mcp/apps/view`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenMcpAppViewResponse {
    pub view_id: String,
    /// Short-lived token bound to this view; required on every view RPC.
    pub token: String,
    pub server_id: String,
    pub server_name: String,
    pub tool_name: String,
    #[serde(rename = "resourceUri")]
    pub resource_uri: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

// ---------------------------------------------------------------------------
// View RPC
// ---------------------------------------------------------------------------

/// Host context echoed to the view (theme, layout, locale).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpAppHostContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default, rename = "displayMode", skip_serializing_if = "Option::is_none")]
    pub display_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(rename = "containerDimensions", default, skip_serializing_if = "Option::is_none")]
    pub container_dimensions: Option<serde_json::Value>,
}

/// Request body for `POST /api/mcp/apps/rpc`.
#[derive(Debug, Clone, Deserialize)]
pub struct McpAppsRpcEnvelope {
    pub view_id: String,
    pub token: String,
    #[serde(default, rename = "hostContext")]
    pub host_context: Option<McpAppHostContext>,
    /// Set after the user approved a mutating `tools/call` in the renderer.
    ///
    /// The host answers such calls with the `CONFIRMATION_REQUIRED` error
    /// code until the renderer replays them with this flag set.
    #[serde(default)]
    pub confirmed: bool,
    pub request: McpAppsRpcRequest,
}

/// A JSON-RPC request from the view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpAppsRpcRequest {
    #[serde(default)]
    pub jsonrpc: Option<String>,
    /// JSON-RPC id.  Absent for notifications; echoed verbatim in the response.
    #[serde(default)]
    pub id: Option<serde_json::Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<serde_json::Value>,
}

/// A JSON-RPC response to the view, plus the side effect the renderer must run.
#[derive(Debug, Clone, Serialize)]
pub struct McpAppsRpcResponse {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<McpAppsRpcError>,
    /// Side effect for the renderer; absent when the method has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<McpAppUiAction>,
}

impl McpAppsRpcResponse {
    /// Build a successful response.
    pub fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            result: Some(result),
            error: None,
            action: None,
        }
    }

    /// Build an error response.
    pub fn error(id: serde_json::Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            result: None,
            error: Some(McpAppsRpcError {
                code,
                message: message.into(),
                data: None,
            }),
            action: None,
        }
    }

    /// Attach the side effect the renderer must execute.
    pub fn with_action(mut self, action: McpAppUiAction) -> Self {
        self.action = Some(action);
        self
    }
}

/// A JSON-RPC error response.
#[derive(Debug, Clone, Serialize)]
pub struct McpAppsRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// Side effects the renderer executes on behalf of a view.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpAppUiAction {
    /// Insert text into the composer.  P1 never auto-sends.
    SendMessage { text: String },
    /// Open an external link through the desktop shell.
    OpenLink { url: String },
    /// Resize the view iframe.
    Resize { height: u32 },
    /// Switch between the inline card and the fullscreen overlay.
    SetDisplayMode { mode: String },
    /// Context the view wants the model to see on subsequent turns.
    ///
    /// The renderer keeps the latest value per view and prepends its text to
    /// the next composer prefill, so the user reviews it before sending.
    UpdateModelContext {
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        structured: Option<serde_json::Value>,
    },
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

/// Response body for `GET /api/mcp/apps/resource`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpAppResourceResponse {
    pub server_id: String,
    pub uri: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn descriptor_serializes_camel_case() {
        let descriptor = McpAppDescriptor {
            server_id: "mcp_1".into(),
            server_name: "demo".into(),
            tool_name: "render_demo".into(),
            title: Some("Demo".into()),
            description: None,
            resource_uri: "ui://demo/app.html".into(),
            prefers_border: Some(true),
            domain: Some("example.com".into()),
        };
        let value = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(value["resourceUri"], "ui://demo/app.html");
        assert_eq!(value["prefersBorder"], true);
        assert!(value.get("description").is_none());
    }

    #[test]
    fn view_request_accepts_camel_and_snake() {
        let camel: OpenMcpAppViewRequest = serde_json::from_value(json!({
            "server_id": "mcp_1",
            "resourceUri": "ui://demo/app.html"
        }))
        .unwrap();
        assert_eq!(camel.resource_uri.as_deref(), Some("ui://demo/app.html"));
    }

    #[test]
    fn rpc_response_omits_empty_fields() {
        let response = McpAppsRpcResponse::ok(json!(1), json!({}));
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 1);
        assert_eq!(value["result"], json!({}));
        assert!(value.get("error").is_none());
        assert!(value.get("action").is_none());
    }

    #[test]
    fn ui_action_is_tagged() {
        let value = serde_json::to_value(McpAppUiAction::SendMessage { text: "hi".into() }).unwrap();
        assert_eq!(value, json!({ "type": "send_message", "text": "hi" }));

        let value = serde_json::to_value(McpAppUiAction::Resize { height: 320 }).unwrap();
        assert_eq!(value, json!({ "type": "resize", "height": 320 }));
    }
}
