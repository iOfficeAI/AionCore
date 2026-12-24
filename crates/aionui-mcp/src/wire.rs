//! Minimal JSON-RPC 2.0 wire types and transport helpers.
//!
//! Shared by the one-shot connection test (`connection_test`) and the
//! long-lived MCP Apps client (`client`).  Only the subset needed by both
//! call sites lives here: request/response/notification envelopes, SSE
//! framing, HTTP header construction, and response parsing.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// JSON-RPC message types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub(crate) struct JsonRpcRequest {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct JsonRpcNotification {
    pub jsonrpc: &'static str,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

/// A JSON-RPC response, a notification, or a server-initiated request.
///
/// The SSE client dispatcher distinguishes the three by the presence of
/// `id` (responses and server requests) and `method` (notifications and
/// server requests).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JsonRpcResponse {
    #[allow(dead_code)]
    pub jsonrpc: String,
    pub id: Option<u64>,
    /// Present on server-initiated requests; absent on responses.
    #[serde(default)]
    pub method: Option<String>,
    /// Present on notifications (e.g. `notifications/tools/list_changed`).
    #[serde(default)]
    pub params: Option<serde_json::Value>,
    pub result: Option<serde_json::Value>,
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

/// A single SSE event parsed from the stream.
#[derive(Debug, Clone)]
pub(crate) struct SseEvent {
    pub event_type: String,
    pub data: String,
}

// ---------------------------------------------------------------------------
// SSE helpers
// ---------------------------------------------------------------------------

/// Read SSE events from a streaming HTTP response and forward via channel.
pub(crate) async fn read_sse_events(mut resp: reqwest::Response, tx: mpsc::Sender<SseEvent>) {
    let mut buffer = String::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                // Normalize line endings for consistent parsing
                let text = String::from_utf8_lossy(&chunk);
                buffer.push_str(&text.replace("\r\n", "\n"));
                while let Some(event) = parse_next_sse_event(&mut buffer) {
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
            }
            Ok(None) | Err(_) => return,
        }
    }
}

/// Parse the next complete SSE event from the buffer.
///
/// An SSE event is terminated by a blank line (`\n\n`).
/// Returns `None` if no complete event is available yet.
fn parse_next_sse_event(buffer: &mut String) -> Option<SseEvent> {
    let end = buffer.find("\n\n")?;
    let event_text: String = buffer.drain(..end + 2).collect();

    let mut event_type = String::new();
    let mut data_parts: Vec<&str> = Vec::new();

    for line in event_text.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event_type = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("data:") {
            // SSE spec: strip one leading space if present
            data_parts.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }

    Some(SseEvent {
        event_type,
        data: data_parts.join("\n"),
    })
}

/// Wait for an `endpoint` event from the SSE stream and resolve the URL.
pub(crate) async fn wait_for_endpoint(
    event_rx: &mut mpsc::Receiver<SseEvent>,
    base_url: &str,
) -> Result<String, String> {
    loop {
        match event_rx.recv().await {
            Some(event) if event.event_type == "endpoint" => {
                return resolve_endpoint_url(base_url, &event.data);
            }
            Some(_) => continue,
            None => return Err("SSE stream closed before endpoint event".into()),
        }
    }
}

/// Wait for the next JSON-RPC response from the SSE stream.
pub(crate) async fn wait_for_jsonrpc_response(
    event_rx: &mut mpsc::Receiver<SseEvent>,
) -> Result<JsonRpcResponse, String> {
    loop {
        match event_rx.recv().await {
            Some(event) if event.event_type == "message" => {
                let resp: JsonRpcResponse =
                    serde_json::from_str(&event.data).map_err(|e| format!("Invalid JSON-RPC in SSE: {e}"))?;
                if resp.id.is_some() {
                    return Ok(resp);
                }
            }
            Some(_) => continue,
            None => return Err("SSE stream closed before response".into()),
        }
    }
}

/// Resolve a potentially relative endpoint URL against a base URL.
fn resolve_endpoint_url(base_url: &str, endpoint: &str) -> Result<String, String> {
    let base = reqwest::Url::parse(base_url).map_err(|e| format!("Invalid base URL: {e}"))?;
    base.join(endpoint)
        .map(|u| u.to_string())
        .map_err(|e| format!("Invalid endpoint URL: {e}"))
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

/// Build an HTTP header map from a string-to-string map.
pub(crate) fn build_http_headers(headers: &HashMap<String, String>) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
        }
    }
    map
}

/// Parse a JSON-RPC response from an HTTP response body.
///
/// Handles both `application/json` and `text/event-stream` content types
/// (Streamable HTTP servers may respond with either).
pub(crate) async fn parse_http_response(resp: reqwest::Response) -> Result<JsonRpcResponse, String> {
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"));

    let body = resp.text().await.map_err(|e| format!("Failed to read response: {e}"))?;

    if is_sse {
        extract_jsonrpc_from_sse(&body)
    } else {
        serde_json::from_str(&body).map_err(|e| format!("Invalid JSON-RPC response: {e}"))
    }
}

/// Extract the first JSON-RPC response from SSE event data.
fn extract_jsonrpc_from_sse(body: &str) -> Result<JsonRpcResponse, String> {
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.strip_prefix(' ').unwrap_or(data);
            if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(data)
                && resp.id.is_some()
            {
                return Ok(resp);
            }
        }
    }
    Err("No JSON-RPC response found in SSE data".into())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- SSE event parsing ------------------------------------------------

    #[test]
    fn parse_sse_event_basic() {
        let mut buf = "event: endpoint\ndata: /messages\n\n".to_string();
        let event = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(event.event_type, "endpoint");
        assert_eq!(event.data, "/messages");
        assert!(buf.is_empty());
    }

    #[test]
    fn parse_sse_event_with_json_data() {
        let mut buf = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n".to_string();
        let event = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(event.event_type, "message");
        assert!(event.data.contains("jsonrpc"));
    }

    #[test]
    fn parse_sse_event_multiline_data() {
        let mut buf = "event: message\ndata: line1\ndata: line2\n\n".to_string();
        let event = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(event.data, "line1\nline2");
    }

    #[test]
    fn parse_sse_event_no_leading_space() {
        let mut buf = "event: test\ndata:no-space\n\n".to_string();
        let event = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(event.data, "no-space");
    }

    #[test]
    fn parse_sse_event_incomplete_returns_none() {
        let mut buf = "event: endpoint\ndata: /msg".to_string();
        assert!(parse_next_sse_event(&mut buf).is_none());
        assert_eq!(buf, "event: endpoint\ndata: /msg");
    }

    #[test]
    fn parse_sse_event_empty_buffer() {
        let mut buf = String::new();
        assert!(parse_next_sse_event(&mut buf).is_none());
    }

    #[test]
    fn parse_sse_event_multiple_in_buffer() {
        let mut buf = "event: a\ndata: 1\n\nevent: b\ndata: 2\n\n".to_string();
        let first = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(first.event_type, "a");
        assert_eq!(first.data, "1");
        let second = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(second.event_type, "b");
        assert_eq!(second.data, "2");
    }

    // -- URL resolution ---------------------------------------------------

    #[test]
    fn resolve_absolute_endpoint() {
        let result = resolve_endpoint_url("https://example.com/sse", "https://other.com/messages");
        assert_eq!(result.unwrap(), "https://other.com/messages");
    }

    #[test]
    fn resolve_relative_endpoint() {
        let result = resolve_endpoint_url("https://example.com/sse", "/messages?s=123");
        assert_eq!(result.unwrap(), "https://example.com/messages?s=123");
    }

    #[test]
    fn resolve_relative_path_endpoint() {
        let result = resolve_endpoint_url("https://example.com/mcp/sse", "messages");
        assert_eq!(result.unwrap(), "https://example.com/mcp/messages");
    }

    #[test]
    fn resolve_invalid_base_url() {
        let result = resolve_endpoint_url("not-a-url", "/messages");
        assert!(result.is_err());
    }

    // -- HTTP header builder ----------------------------------------------

    #[test]
    fn build_headers_from_map() {
        let mut map = HashMap::new();
        map.insert("Authorization".into(), "Bearer tok".into());
        map.insert("X-Custom".into(), "val".into());
        let headers = build_http_headers(&map);
        assert_eq!(headers.get("authorization").unwrap().to_str().unwrap(), "Bearer tok");
        assert_eq!(headers.get("x-custom").unwrap().to_str().unwrap(), "val");
    }

    #[test]
    fn build_headers_empty() {
        let headers = build_http_headers(&HashMap::new());
        assert!(headers.is_empty());
    }

    // -- JSON-RPC deserialization -----------------------------------------

    #[test]
    fn response_with_result_deserializes() {
        let resp: JsonRpcResponse = serde_json::from_str(r#"{"jsonrpc":"2.0","id":7,"result":{"tools":[]}}"#).unwrap();
        assert_eq!(resp.id, Some(7));
        assert!(resp.method.is_none());
        assert!(resp.result.is_some());
        assert!(resp.error.is_none());
    }

    #[test]
    fn response_with_error_includes_data() {
        let resp: JsonRpcResponse = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"nope","data":{"hint":"x"}}}"#,
        )
        .unwrap();
        let error = resp.error.unwrap();
        assert_eq!(error.code, -32601);
        assert_eq!(error.message, "nope");
        assert_eq!(error.data.unwrap()["hint"], "x");
    }

    #[test]
    fn notification_has_no_id() {
        let resp: JsonRpcResponse =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"notifications/message","params":{}}"#).unwrap();
        assert!(resp.id.is_none());
        assert_eq!(resp.method.as_deref(), Some("notifications/message"));
    }

    #[test]
    fn server_request_has_id_and_method() {
        let resp: JsonRpcResponse =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":9,"method":"sampling/createMessage"}"#).unwrap();
        assert_eq!(resp.id, Some(9));
        assert_eq!(resp.method.as_deref(), Some("sampling/createMessage"));
        assert!(resp.result.is_none());
        assert!(resp.error.is_none());
    }

    // -- extract_jsonrpc_from_sse -----------------------------------------

    #[test]
    fn extract_jsonrpc_from_sse_basic() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        let resp = extract_jsonrpc_from_sse(body).unwrap();
        assert_eq!(resp.id, Some(1));
    }

    #[test]
    fn extract_jsonrpc_skips_notifications() {
        let body =
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"log\"}\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        let resp = extract_jsonrpc_from_sse(body).unwrap();
        assert_eq!(resp.id, Some(1));
    }

    #[test]
    fn extract_jsonrpc_from_sse_no_response() {
        let body = "data: not json\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"log\"}\n";
        assert!(extract_jsonrpc_from_sse(body).is_err());
    }

    // -- Serialization ----------------------------------------------------

    #[test]
    fn request_omits_absent_params() {
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id: 1,
            method: "ping".into(),
            params: None,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert!(json.get("params").is_none());
        assert_eq!(json["id"], 1);
    }

    #[test]
    fn notification_omits_absent_params() {
        let notification = JsonRpcNotification {
            jsonrpc: "2.0",
            method: "notifications/initialized".into(),
            params: None,
        };
        let json = serde_json::to_value(&notification).unwrap();
        assert!(json.get("params").is_none());
        assert_eq!(json["method"], "notifications/initialized");
    }
}
