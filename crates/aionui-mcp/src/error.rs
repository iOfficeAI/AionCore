/// MCP crate-level errors.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP server not found: {0}")]
    NotFound(String),

    #[error("MCP server name conflict: {0}")]
    Conflict(String),

    #[error("Invalid MCP server edit: {0}")]
    InvalidEdit(String),

    #[error("Invalid transport configuration: {0}")]
    InvalidTransport(String),

    #[error("Agent CLI not installed: {0}")]
    AgentNotInstalled(String),

    #[error("Agent operation failed: {0}")]
    AgentOperationFailed(String),

    #[error("Connection test failed: {0}")]
    ConnectionFailed(String),

    #[error("OAuth error: {0}")]
    OAuth(String),

    /// An MCP Apps view was requested for a server/tool that has no app.
    #[error("MCP app not found: {0}")]
    AppNotFound(String),

    /// The user turned the MCP Apps host off in settings.  Routes answer 404
    /// so the feature looks absent rather than broken.
    #[error("MCP Apps is disabled in settings")]
    AppsDisabled,

    /// A view token is unknown, expired, or bound to a different view.
    #[error("Invalid MCP app view token: {0}")]
    InvalidViewToken(String),

    /// A `ui://` resource returned a MIME type other than
    /// `text/html;profile=mcp-app`.
    #[error("Unsupported MCP app resource MIME type: {0}")]
    UnsupportedMime(String),

    /// A view requested a resource outside the allowed URI schemes.
    #[error("Unsupported MCP app resource URI scheme: {0}")]
    UnsupportedScheme(String),

    /// A view resource exceeds the configured size limit.
    #[error("MCP app resource too large: {actual} bytes exceeds {limit} byte limit")]
    ResourceTooLarge { limit: usize, actual: usize },

    /// The view tried to call a tool outside its bound server's catalog.
    #[error("MCP tool not allowed for this view: {0}")]
    ToolNotAllowed(String),

    /// A request to the upstream MCP server exceeded its timeout.
    #[error("MCP request timed out: {0}")]
    UpstreamTimeout(String),

    /// `ui/open-link` was denied by the host allowlist.
    #[error("MCP open-link denied: {0}")]
    OpenLinkDenied(String),

    /// A view hit a host-imposed limit (message size, JSON depth, rate,
    /// concurrency, or live view count).
    #[error("MCP Apps limit exceeded: {kind} (limit {limit})")]
    LimitExceeded { kind: &'static str, limit: usize },

    /// The upstream MCP server returned a JSON-RPC error response.
    #[error("MCP RPC error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },

    #[error("{0}")]
    Database(#[from] aionui_db::DbError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_messages() {
        assert_eq!(
            McpError::NotFound("mcp_1".into()).to_string(),
            "MCP server not found: mcp_1"
        );
        assert_eq!(
            McpError::InvalidTransport("bad".into()).to_string(),
            "Invalid transport configuration: bad"
        );
        assert_eq!(
            McpError::InvalidEdit("rename forbidden".into()).to_string(),
            "Invalid MCP server edit: rename forbidden"
        );
    }
}
