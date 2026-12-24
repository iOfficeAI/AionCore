//! MCP Apps host.
//!
//! P1 hosts interactive views served by MCP servers through the
//! `text/html;profile=mcp-app` extension: an app catalog, `ui://` resource
//! fetching, view sessions, and view → host JSON-RPC dispatch.

pub mod host;
pub mod resource;
pub mod types;
pub mod view_rpc;

pub use host::{
    DEFAULT_CLIENT_IDLE_TTL, DEFAULT_IDLE_TTL, MAX_VIEW_RPC_BYTES, MAX_VIEW_RPC_JSON_DEPTH, MAX_VIEWS_PER_CONVERSATION,
    McpAppsHost, RESOURCE_CACHE_TTL,
};
pub use resource::{MAX_APP_RESOURCE_BYTES, MCP_APP_MIME, UiResource, fetch_ui_resource};
pub use types::{UiMeta, ViewRpcLimiter, ViewSession, normalize_ui_meta};
pub use view_rpc::{ToolCatalogEntry, dispatch, validate_open_link};
