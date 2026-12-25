//! MCP Apps host: connection ownership, app catalog, view sessions, and
//! view JSON-RPC routing.
//!
//! Each (user, server) pair owns at most one long-lived [`McpClient`]; views
//! are cheap records bound to a client, a tool, and a `ui://` resource.
//! Sessions expire after an idle TTL and are swept lazily on every operation.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aionui_api_types::{
    McpAppDescriptor, McpAppResourceResponse, McpAppsRpcEnvelope, McpAppsRpcResponse, McpServerResponse,
    OpenMcpAppViewRequest, OpenMcpAppViewResponse, WebSocketMessage,
};
use aionui_db::ISettingsRepository;
use aionui_realtime::EventBroadcaster;
use dashmap::DashMap;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tracing::{info, warn};
use uuid::Uuid;

use crate::client::{McpAuth, McpClient, McpClientOptions, ServerNotification};
use crate::error::McpError;
use crate::oauth_service::McpOAuthService;
use crate::service::McpConfigService;
use crate::types::McpServerTransport;

use super::resource::fetch_ui_resource;
use super::types::{ViewRpcLimiter, ViewSession, normalize_ui_meta};
use super::view_rpc::{ToolCatalogEntry, ViewRpcContext, dispatch};

/// Views expire after 30 minutes without an RPC.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

/// Idle MCP connections are closed after 5 minutes without use.
///
/// HTTP connections are cheap to reopen (one `initialize` roundtrip), so
/// recycling them bounds the sockets a long-running backend holds.
pub const DEFAULT_CLIENT_IDLE_TTL: Duration = Duration::from_secs(5 * 60);

/// Fetched app resources are reused for one minute.
pub const RESOURCE_CACHE_TTL: Duration = Duration::from_secs(60);

/// Maximum serialized view RPC message (1 MiB).
pub const MAX_VIEW_RPC_BYTES: usize = 1024 * 1024;

/// Maximum JSON nesting depth accepted from a view.
pub const MAX_VIEW_RPC_JSON_DEPTH: usize = 64;

/// Maximum live views per conversation (per user when no conversation id).
pub const MAX_VIEWS_PER_CONVERSATION: usize = 8;

/// P1 only exposes `ui://` resources to views.
const UI_RESOURCE_SCHEME_PREFIX: &str = "ui://";

/// Hosts MCP Apps views for one backend process.
///
/// Cloning is cheap; all clones share the connection pool and view registry.
#[derive(Clone)]
pub struct McpAppsHost {
    inner: Arc<AppsHostInner>,
}

/// WebSocket event carrying MCP server notifications to the renderer.
pub const MCP_APP_EVENT: &str = "mcp.app";

/// Capacity of the per-connection notification channel.
const NOTIFICATION_CHANNEL_CAPACITY: usize = 64;

struct AppsHostInner {
    config_service: McpConfigService,
    settings_repo: Arc<dyn ISettingsRepository>,
    oauth_service: McpOAuthService,
    /// Carries server notifications to the owning user's renderer.
    event_bus: Arc<dyn EventBroadcaster>,
    http_client: reqwest::Client,
    idle_ttl: Duration,
    client_idle_ttl: Duration,
    /// Keyed by `"{user_id}:{server_id}"`.
    clients: DashMap<String, ClientEntry>,
    views: DashMap<String, ViewSession>,
    resources: DashMap<ResourceCacheKey, CachedResource>,
}

/// Long-lived connection plus the bookkeeping for idle recycling.
struct ClientEntry {
    client: Arc<McpClient>,
    last_used: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResourceCacheKey {
    user_id: String,
    server_id: String,
    uri: String,
}

struct CachedResource {
    fetched_at: Instant,
    resource: McpAppResourceResponse,
}

impl McpAppsHost {
    pub fn new(
        config_service: McpConfigService,
        settings_repo: Arc<dyn ISettingsRepository>,
        oauth_service: McpOAuthService,
        event_bus: Arc<dyn EventBroadcaster>,
        http_client: reqwest::Client,
    ) -> Self {
        Self::with_idle_ttl(
            config_service,
            settings_repo,
            oauth_service,
            event_bus,
            http_client,
            DEFAULT_IDLE_TTL,
        )
    }

    /// Build a host with an explicit view idle TTL (tests use short values).
    pub fn with_idle_ttl(
        config_service: McpConfigService,
        settings_repo: Arc<dyn ISettingsRepository>,
        oauth_service: McpOAuthService,
        event_bus: Arc<dyn EventBroadcaster>,
        http_client: reqwest::Client,
        idle_ttl: Duration,
    ) -> Self {
        Self::with_ttls(
            config_service,
            settings_repo,
            oauth_service,
            event_bus,
            http_client,
            idle_ttl,
            DEFAULT_CLIENT_IDLE_TTL,
        )
    }

    /// Build a host with explicit view and connection idle TTLs.
    #[allow(clippy::too_many_arguments)]
    pub fn with_ttls(
        config_service: McpConfigService,
        settings_repo: Arc<dyn ISettingsRepository>,
        oauth_service: McpOAuthService,
        event_bus: Arc<dyn EventBroadcaster>,
        http_client: reqwest::Client,
        idle_ttl: Duration,
        client_idle_ttl: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(AppsHostInner {
                config_service,
                settings_repo,
                oauth_service,
                event_bus,
                http_client,
                idle_ttl,
                client_idle_ttl,
                clients: DashMap::new(),
                views: DashMap::new(),
                resources: DashMap::new(),
            }),
        }
    }

    /// Number of live views (test/observability hook).
    pub fn view_count(&self) -> usize {
        self.inner.views.len()
    }

    /// Number of cached MCP connections (test/observability hook).
    pub fn client_count(&self) -> usize {
        self.inner.clients.len()
    }

    /// Whether the user has the MCP Apps host enabled in settings.
    ///
    /// A missing settings row means "never persisted", which the schema's
    /// `NOT NULL DEFAULT 1` defines as enabled.
    pub async fn is_enabled(&self, user_id: &str) -> Result<bool, McpError> {
        let settings = self
            .inner
            .settings_repo
            .get_settings(user_id)
            .await
            .map_err(McpError::Database)?;
        Ok(settings.is_none_or(|settings| settings.mcp_apps_enabled))
    }

    /// Reject the request when the feature is disabled.
    async fn ensure_enabled(&self, user_id: &str) -> Result<(), McpError> {
        if self.is_enabled(user_id).await? {
            Ok(())
        } else {
            Err(McpError::AppsDisabled)
        }
    }

    // -- Catalog -----------------------------------------------------------

    /// List MCP apps exposed by the user's servers.
    ///
    /// `server_id` narrows the catalog to one server and propagates its
    /// errors; without it, servers that fail to connect are skipped.
    pub async fn catalog(&self, user_id: &str, server_id: Option<&str>) -> Result<Vec<McpAppDescriptor>, McpError> {
        self.ensure_enabled(user_id).await?;
        self.sweep_expired();
        if let Some(server_id) = server_id {
            let server = self.inner.config_service.get_server(user_id, server_id).await?;
            return self.server_catalog(user_id, &server).await;
        }

        let mut descriptors = Vec::new();
        for server in self.inner.config_service.list_servers(user_id).await? {
            if !server.enabled {
                continue;
            }
            match self.server_catalog(user_id, &server).await {
                Ok(mut apps) => descriptors.append(&mut apps),
                Err(error) => warn!(
                    server_id = %server.id,
                    %error,
                    "skipping MCP server while building the app catalog"
                ),
            }
        }
        Ok(descriptors)
    }

    async fn server_catalog(
        &self,
        user_id: &str,
        server: &McpServerResponse,
    ) -> Result<Vec<McpAppDescriptor>, McpError> {
        let client = self.client_for(user_id, server).await?;
        let result = client.request("tools/list", None).await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut descriptors = Vec::new();
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(ui) = normalize_ui_meta(tool.get("_meta")) else {
                continue;
            };
            if !ui.resource_uri.starts_with(UI_RESOURCE_SCHEME_PREFIX) {
                continue;
            }
            descriptors.push(McpAppDescriptor {
                server_id: server.id.clone(),
                server_name: server.name.clone(),
                tool_name: name.to_owned(),
                title: tool.get("title").and_then(Value::as_str).map(str::to_owned),
                description: tool.get("description").and_then(Value::as_str).map(str::to_owned),
                resource_uri: ui.resource_uri,
                prefers_border: ui.prefers_border,
                domain: ui.domain,
            });
        }
        Ok(descriptors)
    }

    // -- Views -------------------------------------------------------------

    /// Bind a new view to an MCP app and validate its resource up front.
    ///
    /// Either `tool_name` or `resource_uri` must be provided; when both are,
    /// the URI must match what the tool advertises.
    pub async fn open_view(
        &self,
        user_id: &str,
        request: OpenMcpAppViewRequest,
    ) -> Result<OpenMcpAppViewResponse, McpError> {
        self.ensure_enabled(user_id).await?;
        self.sweep_expired();
        let server = self
            .inner
            .config_service
            .get_server(user_id, &request.server_id)
            .await?;
        let apps = self.server_catalog(user_id, &server).await?;

        let app = match (request.tool_name.as_deref(), request.resource_uri.as_deref()) {
            (Some(tool_name), _) => apps.iter().find(|app| app.tool_name == tool_name).cloned(),
            (None, Some(uri)) => apps.iter().find(|app| app.resource_uri == uri).cloned(),
            (None, None) => None,
        };

        let (tool_name, resource_uri, domain) = match app {
            Some(app) => {
                if let Some(uri) = request.resource_uri.as_deref()
                    && uri != app.resource_uri
                {
                    return Err(McpError::AppNotFound(format!(
                        "tool '{}' renders '{}', not '{uri}'",
                        app.tool_name, app.resource_uri
                    )));
                }
                (app.tool_name, app.resource_uri, app.domain)
            }
            None => {
                let Some(uri) = request.resource_uri.clone() else {
                    return Err(McpError::AppNotFound(format!(
                        "server '{}' has no MCP app for the requested tool",
                        request.server_id
                    )));
                };
                (request.tool_name.clone().unwrap_or_default(), uri, None)
            }
        };

        // Validate the resource now so the renderer never receives a view id
        // it cannot load.
        let resource = self.read_resource(user_id, &server.id, &resource_uri).await?;

        // Cap live views per conversation (per user when unbound) so a
        // renderer bug cannot grow the registry without bound.
        let live_views = self
            .inner
            .views
            .iter()
            .filter(|view| {
                view.user_id == user_id && view.conversation_id.as_deref() == request.conversation_id.as_deref()
            })
            .count();
        if live_views >= MAX_VIEWS_PER_CONVERSATION {
            warn!(
                user_id,
                server_id = %server.id,
                tool_name,
                live_views,
                "rejecting MCP app view: live view limit reached"
            );
            return Err(McpError::LimitExceeded {
                kind: "views",
                limit: MAX_VIEWS_PER_CONVERSATION,
            });
        }

        let now = Instant::now();
        let view_id = Uuid::now_v7().to_string();
        let token = Uuid::now_v7().to_string();
        info!(
            user_id,
            server_id = %server.id,
            tool_name,
            view_id,
            resource_uri,
            "opened MCP app view"
        );
        self.inner.views.insert(
            view_id.clone(),
            ViewSession {
                view_id: view_id.clone(),
                token: token.clone(),
                user_id: user_id.to_owned(),
                conversation_id: request.conversation_id,
                server_id: server.id.clone(),
                server_name: server.name.clone(),
                tool_name: tool_name.clone(),
                resource_uri: resource_uri.clone(),
                mime_type: resource.mime_type.clone(),
                domain,
                created_at: now,
                last_active: now,
                rpc_limiter: Arc::new(ViewRpcLimiter::new()),
            },
        );

        Ok(OpenMcpAppViewResponse {
            view_id,
            token,
            server_id: server.id,
            server_name: server.name,
            tool_name,
            resource_uri,
            mime_type: resource.mime_type,
        })
    }

    /// Close a view.  Idempotent; rejects views owned by another user.
    pub fn close_view(&self, user_id: &str, view_id: &str) -> Result<(), McpError> {
        let owned_by_user = match self.inner.views.get(view_id) {
            None => return Ok(()),
            Some(view) => view.user_id == user_id,
        };
        if !owned_by_user {
            return Err(McpError::InvalidViewToken(view_id.to_owned()));
        }
        self.inner.views.remove(view_id);
        Ok(())
    }

    /// Dispatch one view JSON-RPC request.
    ///
    /// The token must match the view and bind it to the calling user; the
    /// view's server and tool catalog are enforced by the dispatcher.
    pub async fn dispatch_rpc(
        &self,
        user_id: &str,
        envelope: McpAppsRpcEnvelope,
    ) -> Result<McpAppsRpcResponse, McpError> {
        self.ensure_enabled(user_id).await?;
        self.sweep_expired();
        let started = Instant::now();
        let Some(view) = self.inner.views.get(&envelope.view_id).map(|view| view.clone()) else {
            return Err(McpError::AppNotFound(envelope.view_id));
        };
        if view.user_id != user_id || view.token != envelope.token {
            warn!(
                user_id,
                view_id = %envelope.view_id,
                "rejecting MCP app view RPC: token does not match the view"
            );
            return Err(McpError::InvalidViewToken(envelope.view_id));
        }

        // Message-size and nesting limits come before any side effect.
        let message_bytes = serde_json::to_vec(&envelope.request).map_or(usize::MAX, |bytes| bytes.len());
        if message_bytes > MAX_VIEW_RPC_BYTES {
            warn!(user_id, view_id = %view.view_id, message_bytes, "rejecting MCP app view RPC: message too large");
            return Err(McpError::LimitExceeded {
                kind: "message_bytes",
                limit: MAX_VIEW_RPC_BYTES,
            });
        }
        if let Some(params) = envelope.request.params.as_ref()
            && json_depth(params) > MAX_VIEW_RPC_JSON_DEPTH
        {
            warn!(user_id, view_id = %view.view_id, "rejecting MCP app view RPC: JSON nesting too deep");
            return Err(McpError::LimitExceeded {
                kind: "json_depth",
                limit: MAX_VIEW_RPC_JSON_DEPTH,
            });
        }

        let _permit = view.rpc_limiter.acquire()?;
        self.touch_view(&view.view_id);

        let method = envelope.request.method.clone();
        let server = self.inner.config_service.get_server(user_id, &view.server_id).await?;
        let client = self.client_for(user_id, &server).await?;
        // Only `tools/call` needs the catalog; skip the roundtrip otherwise.
        let tool_catalog = if envelope.request.method == "tools/call" {
            self.tool_catalog(&client).await?
        } else {
            Vec::new()
        };

        let response = dispatch(
            ViewRpcContext {
                view: &view,
                client: &client,
                host_context: envelope.host_context.as_ref(),
                tool_catalog: &tool_catalog,
                confirmed: envelope.confirmed,
            },
            envelope.request,
        )
        .await;

        // Latency/outcome metric: one structured line per dispatched RPC.
        info!(
            user_id,
            view_id = %view.view_id,
            method = %method,
            duration_ms = started.elapsed().as_millis() as u64,
            ok = response.error.is_none(),
            "MCP app view RPC"
        );
        Ok(response)
    }

    async fn tool_catalog(&self, client: &McpClient) -> Result<Vec<ToolCatalogEntry>, McpError> {
        let result = client.request("tools/list", None).await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .iter()
            .filter_map(|tool| {
                let name = tool.get("name").and_then(Value::as_str)?;
                let read_only = tool
                    .get("annotations")
                    .and_then(|annotations| annotations.get("readOnlyHint"))
                    .and_then(Value::as_bool);
                Some(ToolCatalogEntry {
                    name: name.to_owned(),
                    read_only,
                })
            })
            .collect())
    }

    // -- Resources ---------------------------------------------------------

    /// Read a `ui://` resource for the user, with a short-lived cache.
    pub async fn read_resource(
        &self,
        user_id: &str,
        server_id: &str,
        uri: &str,
    ) -> Result<McpAppResourceResponse, McpError> {
        self.ensure_enabled(user_id).await?;
        self.sweep_expired();
        if !uri.starts_with(UI_RESOURCE_SCHEME_PREFIX) {
            return Err(McpError::UnsupportedScheme(uri.to_owned()));
        }

        let key = ResourceCacheKey {
            user_id: user_id.to_owned(),
            server_id: server_id.to_owned(),
            uri: uri.to_owned(),
        };
        if let Some(cached) = self.inner.resources.get(&key)
            && cached.fetched_at.elapsed() < RESOURCE_CACHE_TTL
        {
            return Ok(cached.resource.clone());
        }

        let server = self.inner.config_service.get_server(user_id, server_id).await?;
        let client = self.client_for(user_id, &server).await?;
        let resource = fetch_ui_resource(&client, uri).await?;
        let response = McpAppResourceResponse {
            server_id: server_id.to_owned(),
            uri: uri.to_owned(),
            mime_type: resource.mime_type,
            text: resource.text,
            meta: resource.meta,
        };
        self.inner.resources.insert(
            key,
            CachedResource {
                fetched_at: Instant::now(),
                resource: response.clone(),
            },
        );
        Ok(response)
    }

    // -- Internals ---------------------------------------------------------

    /// Get (or lazily open) the long-lived client for a server.
    ///
    /// The stored OAuth bearer token, when present, is attached to the
    /// connection; a 401 rotates it through [`McpOAuthService`].  Closed SSE
    /// streams are reconnected on the next use; concurrent callers may
    /// briefly race into two connections, and the last one wins.
    async fn client_for(&self, user_id: &str, server: &McpServerResponse) -> Result<Arc<McpClient>, McpError> {
        let key = format!("{user_id}:{}", server.id);
        if let Some(mut entry) = self.inner.clients.get_mut(&key) {
            if entry.client.is_connected() {
                entry.last_used = Instant::now();
                return Ok(entry.client.clone());
            }
            drop(entry);
            self.inner.clients.remove(&key);
        }

        let transport = McpServerTransport::from(server.transport.clone());
        let auth = self.auth_for(user_id, &transport).await;
        // Subscribe before connecting so notifications emitted during the
        // handshake are buffered instead of dropped.
        let (notification_tx, notification_rx) = broadcast::channel(NOTIFICATION_CHANNEL_CAPACITY);
        let options = McpClientOptions {
            auth,
            notifications: Some(notification_tx),
        };
        let client =
            Arc::new(McpClient::connect_with_options(self.inner.http_client.clone(), &transport, options).await?);
        self.spawn_notification_relay(user_id, server, notification_rx);
        self.inner.clients.insert(
            key,
            ClientEntry {
                client: client.clone(),
                last_used: Instant::now(),
            },
        );
        Ok(client)
    }

    /// Relay server notifications to the owning user's WebSocket clients.
    fn spawn_notification_relay(
        &self,
        user_id: &str,
        server: &McpServerResponse,
        mut notifications: broadcast::Receiver<ServerNotification>,
    ) {
        let event_bus = self.inner.event_bus.clone();
        let user_id = user_id.to_owned();
        let server_id = server.id.clone();
        let server_name = server.name.clone();
        tokio::spawn(async move {
            loop {
                match notifications.recv().await {
                    Ok(notification) => {
                        let payload = mcp_app_event_payload(&user_id, &server_id, &server_name, notification);
                        event_bus.broadcast(WebSocketMessage::new(MCP_APP_EVENT, payload));
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(user_id, server_id, skipped, "MCP notification relay lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Resolve the OAuth bearer context for a transport, if a token is stored.
    ///
    /// A broken token store must not make anonymous servers unusable, so
    /// storage failures degrade to "connect without a token" — the server's
    /// 401 then surfaces the authentication problem.
    async fn auth_for(&self, user_id: &str, transport: &McpServerTransport) -> Option<McpAuth> {
        let url = match transport {
            McpServerTransport::Http { url, .. } | McpServerTransport::Sse { url, .. } => url,
            McpServerTransport::Stdio { .. } => return None,
        };
        match self.inner.oauth_service.get_token(user_id, url).await {
            Ok(Some(token)) => Some(McpAuth::new(
                self.inner.oauth_service.clone(),
                user_id,
                url.as_str(),
                token,
            )),
            Ok(None) => None,
            Err(error) => {
                warn!(user_id, %url, %error, "failed to load the MCP OAuth token; connecting without one");
                None
            }
        }
    }

    fn touch_view(&self, view_id: &str) {
        if let Some(mut view) = self.inner.views.get_mut(view_id) {
            view.last_active = Instant::now();
        }
    }

    fn sweep_expired(&self) {
        let idle_ttl = self.inner.idle_ttl;
        self.inner.views.retain(|_, view| view.last_active.elapsed() < idle_ttl);
        self.inner
            .resources
            .retain(|_, cached| cached.fetched_at.elapsed() < RESOURCE_CACHE_TTL);
        let client_idle_ttl = self.inner.client_idle_ttl;
        self.inner.clients.retain(|_, entry| {
            let idle = entry.last_used.elapsed() >= client_idle_ttl;
            if idle {
                // Terminate the server session without blocking the sweep.
                let client = entry.client.clone();
                tokio::spawn(async move { client.close().await });
            }
            !idle
        });
    }
}

impl std::fmt::Debug for McpAppsHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpAppsHost")
            .field("clients", &self.inner.clients.len())
            .field("views", &self.inner.views.len())
            .field("idle_ttl", &self.inner.idle_ttl)
            .finish()
    }
}

/// Map an MCP notification onto the `mcp.app` WebSocket payload.
///
/// `user_id` scopes delivery to the owning user's connections (the router
/// forwards events with a `user_id` field via `broadcast_to_user`); the
/// remaining fields are the renderer's `McpAppServerEvent` contract.
fn mcp_app_event_payload(user_id: &str, server_id: &str, server_name: &str, notification: ServerNotification) -> Value {
    json!({
        "user_id": user_id,
        "server_id": server_id,
        "server_name": server_name,
        "type": notification_kind(&notification.method),
        "method": notification.method,
        "params": notification.params,
        "received_at": aionui_common::now_ms(),
    })
}

/// Normalize the MCP notification method onto the renderer's event type.
fn notification_kind(method: &str) -> &'static str {
    match method {
        "notifications/tools/list_changed" => "tools_list_changed",
        "notifications/resources/list_changed" => "resources_list_changed",
        "notifications/resources/updated" => "resource_updated",
        "notifications/message" => "message",
        _ => "other",
    }
}

/// Compute the maximum JSON nesting depth of `value`.
///
/// `serde_json`'s deserializer caps nesting at 128 by default, so this
/// recursion is bounded even for hostile input.
fn json_depth(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::types::{MAX_VIEW_CONCURRENT_RPCS, MAX_VIEW_RPC_PER_MINUTE};
    use serde_json::json;

    #[test]
    fn json_depth_counts_nesting() {
        assert_eq!(json_depth(&json!(1)), 1);
        assert_eq!(json_depth(&json!("text")), 1);
        assert_eq!(json_depth(&json!({ "a": 1 })), 2);
        assert_eq!(json_depth(&json!({ "a": { "b": [1, 2] } })), 4);
        assert_eq!(json_depth(&json!([[[[]]]])), 4);
    }

    #[test]
    fn notification_kind_normalizes_known_methods() {
        assert_eq!(
            notification_kind("notifications/tools/list_changed"),
            "tools_list_changed"
        );
        assert_eq!(
            notification_kind("notifications/resources/list_changed"),
            "resources_list_changed"
        );
        assert_eq!(notification_kind("notifications/resources/updated"), "resource_updated");
        assert_eq!(notification_kind("notifications/message"), "message");
        assert_eq!(notification_kind("notifications/progress"), "other");
    }

    #[test]
    fn notification_payload_carries_user_and_server() {
        let payload = mcp_app_event_payload(
            "user-1",
            "mcp_1",
            "demo",
            ServerNotification {
                method: "notifications/resources/updated".into(),
                params: Some(json!({ "uri": "ui://demo/app.html" })),
            },
        );

        assert_eq!(payload["user_id"], "user-1");
        assert_eq!(payload["server_id"], "mcp_1");
        assert_eq!(payload["server_name"], "demo");
        assert_eq!(payload["type"], "resource_updated");
        assert_eq!(payload["method"], "notifications/resources/updated");
        assert_eq!(payload["params"]["uri"], "ui://demo/app.html");
        assert!(payload["received_at"].as_i64().unwrap() > 0);
    }

    #[test]
    fn rate_limiter_allows_twenty_per_minute() {
        let limiter = ViewRpcLimiter::new();
        for _ in 0..MAX_VIEW_RPC_PER_MINUTE {
            // The permit is released at the end of each iteration.
            let _permit = limiter.acquire().expect("within the rate limit");
        }
        assert!(matches!(
            limiter.acquire(),
            Err(McpError::LimitExceeded { kind: "rpc_rate", .. })
        ));
    }

    #[test]
    fn rate_limiter_caps_concurrency() {
        let limiter = ViewRpcLimiter::new();
        let mut permits = Vec::new();
        for _ in 0..MAX_VIEW_CONCURRENT_RPCS {
            permits.push(limiter.acquire().expect("within the concurrency limit"));
        }
        assert!(matches!(
            limiter.acquire(),
            Err(McpError::LimitExceeded {
                kind: "rpc_concurrency",
                ..
            })
        ));
    }

    #[test]
    fn rate_limiter_releases_permits_on_drop() {
        let limiter = ViewRpcLimiter::new();
        {
            let _permit = limiter.acquire().unwrap();
        }
        // The permit was released, so a new acquire succeeds even at the cap.
        let mut permits = Vec::new();
        for _ in 0..MAX_VIEW_CONCURRENT_RPCS {
            permits.push(limiter.acquire().expect("permits are released on drop"));
        }
    }
}
