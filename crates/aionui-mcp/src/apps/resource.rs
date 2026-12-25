//! `ui://` app resource fetching for the MCP Apps host.
//!
//! Reads a resource over the long-lived client and enforces the P1 contract:
//! `ui://` scheme only, `text/html;profile=mcp-app` MIME, and a hard size
//! limit.  Caching is handled by the host (per user/server/uri).

use serde_json::Value;

use crate::client::McpClient;
use crate::error::McpError;

/// MIME type MCP Apps must serve their view as.
pub const MCP_APP_MIME: &str = "text/html;profile=mcp-app";

/// Maximum accepted view resource size (5 MiB).
pub const MAX_APP_RESOURCE_BYTES: usize = 5 * 1024 * 1024;

/// P1 only allows `ui://` resources; other schemes are rejected before any
/// network call so a view cannot turn the host into an SSRF proxy.
const ALLOWED_SCHEME_PREFIX: &str = "ui://";

/// A fetched MCP App view resource.
#[derive(Debug, Clone, PartialEq)]
pub struct UiResource {
    pub uri: String,
    pub mime_type: String,
    pub text: String,
    pub meta: Option<Value>,
}

/// Fetch a `ui://` resource through `resources/read`.
///
/// The server must answer with `text/html;profile=mcp-app`; anything else
/// (including a missing `text` part) is rejected.
pub async fn fetch_ui_resource(client: &McpClient, uri: &str) -> Result<UiResource, McpError> {
    if !uri.starts_with(ALLOWED_SCHEME_PREFIX) {
        return Err(McpError::UnsupportedScheme(uri.to_owned()));
    }

    let result = client
        .request("resources/read", Some(serde_json::json!({ "uri": uri })))
        .await?;

    let contents = result
        .get("contents")
        .and_then(Value::as_array)
        .ok_or_else(|| McpError::ConnectionFailed("resources/read response is missing contents".into()))?;

    // Prefer the entry matching the requested URI; fall back to the first.
    let content = contents
        .iter()
        .find(|item| item.get("uri").and_then(Value::as_str) == Some(uri))
        .or_else(|| contents.first())
        .ok_or_else(|| McpError::AppNotFound(uri.to_owned()))?;

    let mime_type = content
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::UnsupportedMime(format!("{uri} has no mimeType")))?;
    if !is_mcp_app_mime(mime_type) {
        return Err(McpError::UnsupportedMime(mime_type.to_owned()));
    }

    let text = content
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::UnsupportedMime(format!("{uri} is not a text resource")))?
        .to_owned();
    if text.len() > MAX_APP_RESOURCE_BYTES {
        return Err(McpError::ResourceTooLarge {
            limit: MAX_APP_RESOURCE_BYTES,
            actual: text.len(),
        });
    }

    Ok(UiResource {
        uri: uri.to_owned(),
        mime_type: mime_type.to_owned(),
        text,
        meta: content.get("_meta").cloned(),
    })
}

/// Returns `true` when `mime` is `text/html;profile=mcp-app`.
///
/// Case-insensitive; parameters may appear in any order and may be quoted.
fn is_mcp_app_mime(mime: &str) -> bool {
    let mut parts = mime.split(';');
    let media_type = parts.next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case("text/html") {
        return false;
    }
    parts.any(|parameter| {
        let parameter = parameter.trim();
        let Some((name, value)) = parameter.split_once('=') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case("profile") && value.trim().trim_matches('"').eq_ignore_ascii_case("mcp-app")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_exact_mcp_app_mime() {
        assert!(is_mcp_app_mime("text/html;profile=mcp-app"));
    }

    #[test]
    fn accepts_case_and_whitespace_variants() {
        assert!(is_mcp_app_mime("Text/HTML; Profile=MCP-APP"));
        assert!(is_mcp_app_mime("text/html; charset=utf-8; profile=mcp-app"));
        assert!(is_mcp_app_mime("text/html;profile=\"mcp-app\""));
    }

    #[test]
    fn rejects_plain_html() {
        assert!(!is_mcp_app_mime("text/html"));
        assert!(!is_mcp_app_mime("text/html; charset=utf-8"));
        assert!(!is_mcp_app_mime("text/plain;profile=mcp-app"));
        assert!(!is_mcp_app_mime("application/xhtml+xml;profile=mcp-app"));
        assert!(!is_mcp_app_mime("text/html;profile=other"));
        assert!(!is_mcp_app_mime(""));
    }
}
