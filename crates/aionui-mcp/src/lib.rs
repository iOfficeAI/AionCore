#![warn(clippy::disallowed_types)]

//! MCP server configuration, multi-agent sync adapters, OAuth, connection
//! testing, the long-lived MCP Apps client, and the MCP Apps host.
pub mod adapter;
pub mod adapters;
pub mod apps;
pub mod client;
pub mod connection_test;
pub mod error;
pub mod oauth_service;
pub mod routes;
pub mod service;
pub mod session_injection;
pub mod sync_service;
pub mod types;
pub(crate) mod wire;

pub use adapter::{DetectedServer, McpAgentAdapter};
pub use adapters::{
    AionrsAdapter, AionuiAdapter, ClaudeAdapter, CodeBuddyAdapter, CodexAdapter, GeminiAdapter, OpencodeAdapter,
    QwenAdapter,
};
pub use apps::McpAppsHost;
pub use client::{CLIENT_PROTOCOL_VERSION, McpClient, McpClientInfo};
pub use connection_test::McpConnectionTestService;
pub use error::McpError;
pub use oauth_service::McpOAuthService;
pub use routes::{McpRouterState, mcp_routes};
pub use service::McpConfigService;
pub use session_injection::{
    AcpMcpCapabilities, AcpSessionMcpServer, ImageGenConfig, NameValuePair, build_builtin_image_gen_server,
    build_session_mcp_servers, parse_acp_mcp_capabilities,
};
pub use sync_service::McpSyncService;
pub use types::{McpServer, McpServerTransport, McpTool};
