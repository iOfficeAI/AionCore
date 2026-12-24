//! Integration tests for the MCP Apps host.
//!
//! Runs the full P1 path against a real SQLite database and an in-process
//! mock MCP server: catalog building, view lifecycle, `ui://` resource
//! validation, view JSON-RPC dispatch, token/user isolation, idle expiry, and
//! the resource cache.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aionui_api_types::{
    CreateMcpServerRequest, McpAppsRpcEnvelope, McpAppsRpcRequest, McpTransport, OpenMcpAppViewRequest,
    OpenMcpAppViewResponse,
};
use aionui_db::ISettingsRepository;
use aionui_mcp::McpAppsHost;
use aionui_mcp::apps::MCP_APP_MIME;
use aionui_mcp::apps::view_rpc::codes;
use aionui_mcp::error::McpError;
use aionui_mcp::service::McpConfigService;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

const TEST_USER_ID: &str = "system_default_user";
const DEMO_URI: &str = "ui://demo/app.html";
const OVERSIZED_URI: &str = "ui://demo/huge.html";
const WRONG_MIME_URI: &str = "ui://demo/plain.html";

// ---------------------------------------------------------------------------
// Mock MCP server
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct MockState {
    resource_reads: Arc<AtomicUsize>,
    initializes: Arc<AtomicUsize>,
}

struct MockServer {
    url: String,
    state: MockState,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    fn resource_reads(&self) -> usize {
        self.state.resource_reads.load(Ordering::SeqCst)
    }

    fn initialize_hits(&self) -> usize {
        self.state.initializes.load(Ordering::SeqCst)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_mock_server() -> MockServer {
    let state = MockState::default();
    let app = Router::new()
        .route("/mcp", post(mock_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    MockServer {
        url: format!("http://{addr}/mcp"),
        state,
        handle,
    }
}

async fn mock_handler(State(state): State<MockState>, body: String) -> Response {
    let Ok(request) = serde_json::from_str::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = request["method"].as_str().unwrap_or_default();
    let Some(id) = request.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };

    match method {
        "initialize" => {
            state.initializes.fetch_add(1, Ordering::SeqCst);
            axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "experimental": { "io.modelcontextprotocol/ui": {} }
                    },
                    "serverInfo": { "name": "mock-app-server", "version": "0.1.0" }
                }
            }))
            .into_response()
        }
        "tools/list" => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "render_demo",
                        "title": "Demo app",
                        "description": "Render the demo app",
                        "inputSchema": { "type": "object" },
                        "annotations": { "readOnlyHint": true },
                        "_meta": {
                            "ui": {
                                "resourceUri": DEMO_URI,
                                "domain": "demo.example.com",
                                "prefersBorder": true
                            }
                        }
                    },
                    {
                        "name": "delete_all",
                        "description": "Delete everything",
                        "annotations": { "readOnlyHint": false }
                    },
                    {
                        "name": "unannotated_tool",
                        "description": "No annotations"
                    }
                ]
            }
        }))
        .into_response(),
        "resources/read" => {
            state.resource_reads.fetch_add(1, Ordering::SeqCst);
            let uri = request["params"]["uri"].as_str().unwrap_or_default();
            match uri {
                DEMO_URI => axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "contents": [{
                            "uri": DEMO_URI,
                            "mimeType": MCP_APP_MIME,
                            "text": "<html><body><h1>Demo</h1></body></html>",
                            "_meta": { "ui": { "domain": "demo.example.com" } }
                        }]
                    }
                }))
                .into_response(),
                WRONG_MIME_URI => axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "contents": [{ "uri": WRONG_MIME_URI, "mimeType": "text/plain", "text": "nope" }]
                    }
                }))
                .into_response(),
                OVERSIZED_URI => axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "contents": [{
                            "uri": OVERSIZED_URI,
                            "mimeType": MCP_APP_MIME,
                            "text": "x".repeat(aionui_mcp::apps::MAX_APP_RESOURCE_BYTES + 1)
                        }]
                    }
                }))
                .into_response(),
                other => axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": format!("unknown resource {other}") }
                }))
                .into_response(),
            }
        }
        "tools/call" => {
            // `arguments.hang` lets concurrency-limit tests keep requests
            // in flight.
            if request["params"]["arguments"]["hang"].as_bool() == Some(true) {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            let name = request["params"]["name"].as_str().unwrap_or_default();
            axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": "ok" }],
                    "structuredContent": { "ok": true, "tool": name }
                }
            }))
            .into_response()
        }
        other => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unknown method {other}") }
        }))
        .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Host setup
// ---------------------------------------------------------------------------

async fn make_host(server: &MockServer, idle_ttl: Duration) -> (McpAppsHost, String) {
    make_host_with_apps(server, idle_ttl, true).await
}

async fn make_host_with_apps(server: &MockServer, idle_ttl: Duration, mcp_apps_enabled: bool) -> (McpAppsHost, String) {
    let (host, server_id, _, _) = make_host_full(
        &server.url,
        idle_ttl,
        aionui_mcp::apps::DEFAULT_CLIENT_IDLE_TTL,
        mcp_apps_enabled,
    )
    .await;
    (host, server_id)
}

/// Records the WebSocket events the host broadcasts.
#[derive(Default)]
struct RecordingBroadcaster {
    events: std::sync::Mutex<Vec<aionui_api_types::WebSocketMessage<Value>>>,
}

impl RecordingBroadcaster {
    fn take(&self) -> Vec<aionui_api_types::WebSocketMessage<Value>> {
        std::mem::take(&mut *self.events.lock().expect("events lock poisoned"))
    }
}

impl aionui_realtime::EventBroadcaster for RecordingBroadcaster {
    fn broadcast(&self, event: aionui_api_types::WebSocketMessage<Value>) {
        self.events.lock().expect("events lock poisoned").push(event);
    }
}

/// Build a host against `server_url` and return the OAuth token repository so
/// tests can seed access tokens, plus the recorded renderer events.
async fn make_host_full(
    server_url: &str,
    idle_ttl: Duration,
    client_idle_ttl: Duration,
    mcp_apps_enabled: bool,
) -> (
    McpAppsHost,
    String,
    Arc<dyn aionui_db::IOAuthTokenRepository>,
    Arc<RecordingBroadcaster>,
) {
    let db = aionui_db::init_database_memory().await.unwrap();
    let repo: Arc<dyn aionui_db::IMcpServerRepository> =
        Arc::new(aionui_db::SqliteMcpServerRepository::new(db.pool().clone()));
    let service = McpConfigService::new(repo);
    let created = service
        .add_server(
            TEST_USER_ID,
            CreateMcpServerRequest {
                name: "mock-app-server".into(),
                description: None,
                transport: McpTransport::Http {
                    url: server_url.to_owned(),
                    headers: HashMap::new(),
                },
                original_json: None,
                builtin: false,
            },
        )
        .await
        .unwrap();
    // `add_server` creates servers disabled; the aggregate catalog only
    // includes enabled servers.
    service.toggle_server(TEST_USER_ID, &created.id).await.unwrap();
    let settings_repo = Arc::new(aionui_db::SqliteSettingsRepository::new(db.pool().clone()));
    settings_repo
        .upsert_settings(TEST_USER_ID, "en-US", true, false, false, false, true, mcp_apps_enabled)
        .await
        .unwrap();
    let settings_repo: Arc<dyn aionui_db::ISettingsRepository> = settings_repo;
    let oauth_repo: Arc<dyn aionui_db::IOAuthTokenRepository> =
        Arc::new(aionui_db::SqliteOAuthTokenRepository::new(db.pool().clone()));
    let oauth_service = aionui_mcp::McpOAuthService::new(oauth_repo.clone(), reqwest::Client::new());
    let recorder = Arc::new(RecordingBroadcaster::default());
    let host = McpAppsHost::with_ttls(
        service,
        settings_repo,
        oauth_service,
        recorder.clone(),
        reqwest::Client::new(),
        idle_ttl,
        client_idle_ttl,
    );
    (host, created.id, oauth_repo, recorder)
}

async fn default_host(server: &MockServer) -> (McpAppsHost, String) {
    make_host(server, Duration::from_secs(60 * 30)).await
}

async fn open_demo_view(host: &McpAppsHost, server_id: &str) -> OpenMcpAppViewResponse {
    host.open_view(
        TEST_USER_ID,
        OpenMcpAppViewRequest {
            server_id: server_id.to_owned(),
            tool_name: Some("render_demo".into()),
            resource_uri: None,
            conversation_id: Some("conv-1".into()),
            host_context: None,
        },
    )
    .await
    .unwrap()
}

fn rpc(view: &OpenMcpAppViewResponse, method: &str, params: Option<Value>) -> McpAppsRpcEnvelope {
    rpc_confirmed(view, method, params, false)
}

fn rpc_confirmed(
    view: &OpenMcpAppViewResponse,
    method: &str,
    params: Option<Value>,
    confirmed: bool,
) -> McpAppsRpcEnvelope {
    McpAppsRpcEnvelope {
        view_id: view.view_id.clone(),
        token: view.token.clone(),
        host_context: None,
        confirmed,
        request: McpAppsRpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(7)),
            method: method.to_owned(),
            params,
        },
    }
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

#[tokio::test]
async fn catalog_lists_only_ui_tools() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let catalog = host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();

    assert_eq!(catalog.len(), 1, "only tools with _meta.ui should be apps: {catalog:?}");
    let app = &catalog[0];
    assert_eq!(app.server_id, server_id);
    assert_eq!(app.server_name, "mock-app-server");
    assert_eq!(app.tool_name, "render_demo");
    assert_eq!(app.title.as_deref(), Some("Demo app"));
    assert_eq!(app.resource_uri, DEMO_URI);
    assert_eq!(app.domain.as_deref(), Some("demo.example.com"));
    assert_eq!(app.prefers_border, Some(true));
}

#[tokio::test]
async fn catalog_without_server_id_aggregates_enabled_servers() {
    let server = spawn_mock_server().await;
    let (host, _server_id) = default_host(&server).await;

    let catalog = host.catalog(TEST_USER_ID, None).await.unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].tool_name, "render_demo");
}

#[tokio::test]
async fn catalog_for_unknown_server_is_not_found() {
    let server = spawn_mock_server().await;
    let (host, _server_id) = default_host(&server).await;

    let error = host.catalog(TEST_USER_ID, Some("mcp_missing")).await.unwrap_err();
    assert!(matches!(error, McpError::NotFound(_)), "got {error:?}");
}

// ---------------------------------------------------------------------------
// View lifecycle
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_view_returns_token_and_mime() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let view = open_demo_view(&host, &server_id).await;

    assert!(!view.view_id.is_empty());
    assert!(!view.token.is_empty());
    assert_ne!(view.view_id, view.token);
    assert_eq!(view.server_name, "mock-app-server");
    assert_eq!(view.tool_name, "render_demo");
    assert_eq!(view.resource_uri, DEMO_URI);
    assert_eq!(view.mime_type, MCP_APP_MIME);
    assert_eq!(host.view_count(), 1);
}

#[tokio::test]
async fn open_view_rejects_unknown_tool() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let error = host
        .open_view(
            TEST_USER_ID,
            OpenMcpAppViewRequest {
                server_id,
                tool_name: Some("no_such_tool".into()),
                resource_uri: None,
                conversation_id: None,
                host_context: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::AppNotFound(_)), "got {error:?}");
    assert_eq!(host.view_count(), 0);
}

#[tokio::test]
async fn open_view_rejects_resource_mismatch() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let error = host
        .open_view(
            TEST_USER_ID,
            OpenMcpAppViewRequest {
                server_id,
                tool_name: Some("render_demo".into()),
                resource_uri: Some("ui://demo/other.html".into()),
                conversation_id: None,
                host_context: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::AppNotFound(_)), "got {error:?}");
}

#[tokio::test]
async fn close_view_is_idempotent() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    host.close_view(TEST_USER_ID, &view.view_id).unwrap();
    assert_eq!(host.view_count(), 0);
    host.close_view(TEST_USER_ID, &view.view_id).unwrap();
}

#[tokio::test]
async fn close_view_rejects_other_users() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let error = host.close_view("other-user", &view.view_id).unwrap_err();
    assert!(matches!(error, McpError::InvalidViewToken(_)), "got {error:?}");
    assert_eq!(host.view_count(), 1, "a rejected close must not remove the view");
}

#[tokio::test]
async fn views_expire_after_idle_ttl() {
    let server = spawn_mock_server().await;
    let (host, server_id) = make_host(&server, Duration::from_millis(50)).await;
    let view = open_demo_view(&host, &server_id).await;

    tokio::time::sleep(Duration::from_millis(120)).await;

    // Any operation sweeps expired views.
    let catalog = host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(host.view_count(), 0, "expired views must be swept");

    let error = host
        .dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", None))
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::AppNotFound(_)), "got {error:?}");
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_resource_returns_html_and_meta() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let resource = host.read_resource(TEST_USER_ID, &server_id, DEMO_URI).await.unwrap();

    assert_eq!(resource.mime_type, MCP_APP_MIME);
    assert!(resource.text.contains("<h1>Demo</h1>"));
    assert_eq!(resource.meta.unwrap()["ui"]["domain"], "demo.example.com");
}

#[tokio::test]
async fn read_resource_rejects_non_ui_scheme() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let error = host
        .read_resource(TEST_USER_ID, &server_id, "https://evil.example.com/app.html")
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::UnsupportedScheme(_)), "got {error:?}");
    assert_eq!(server.resource_reads(), 0, "rejected schemes must not reach the server");
}

#[tokio::test]
async fn read_resource_rejects_wrong_mime() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let error = host
        .read_resource(TEST_USER_ID, &server_id, WRONG_MIME_URI)
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::UnsupportedMime(_)), "got {error:?}");
}

#[tokio::test]
async fn read_resource_rejects_oversized_payload() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    let error = host
        .read_resource(TEST_USER_ID, &server_id, OVERSIZED_URI)
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::ResourceTooLarge { .. }), "got {error:?}");
}

#[tokio::test]
async fn read_resource_is_cached() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    host.read_resource(TEST_USER_ID, &server_id, DEMO_URI).await.unwrap();
    host.read_resource(TEST_USER_ID, &server_id, DEMO_URI).await.unwrap();

    assert_eq!(server.resource_reads(), 1, "the second read must be served from cache");
}

// ---------------------------------------------------------------------------
// View RPC
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_initialize_returns_host_capabilities() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(&view, "ui/initialize", Some(json!({ "protocolVersion": "2026-07-28" }))),
        )
        .await
        .unwrap();

    assert_eq!(response.id, json!(7));
    let result = response.result.unwrap();
    assert_eq!(result["protocolVersion"], "2026-07-28");
    assert_eq!(result["hostInfo"]["name"], "AionUi");
    assert!(result["hostCapabilities"]["openLinks"].is_object());
    // Views gate `app.sendMessage` on the spec's `message` capability.
    assert!(result["hostCapabilities"]["message"].is_object());
    assert!(result["hostCapabilities"]["message"]["text"].is_object());
    assert!(result["hostCapabilities"]["updateModelContext"].is_object());
    assert!(result["hostCapabilities"]["serverTools"].is_object());
    assert!(result["hostCapabilities"]["serverResources"].is_object());
    assert!(result["hostCapabilities"]["sendMessage"].is_null());
    assert_eq!(result["hostContext"]["theme"], "light");
    assert_eq!(result["hostContext"]["displayMode"], "inline");
}

#[tokio::test]
async fn dispatch_open_link_enforces_allowlist() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let allowed = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(
                &view,
                "ui/open-link",
                Some(json!({ "url": "https://demo.example.com/docs" })),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        allowed.action,
        Some(aionui_api_types::McpAppUiAction::OpenLink {
            url: "https://demo.example.com/docs".into()
        })
    );

    let denied = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(
                &view,
                "ui/open-link",
                Some(json!({ "url": "https://evil.example.com/" })),
            ),
        )
        .await
        .unwrap();
    assert_eq!(denied.error.unwrap().code, codes::OPEN_LINK_DENIED);
    assert!(denied.action.is_none());
}

#[tokio::test]
async fn dispatch_message_returns_send_message_action() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(&view, "ui/message", Some(json!({ "content": "run the demo" }))),
        )
        .await
        .unwrap();

    assert_eq!(
        response.action,
        Some(aionui_api_types::McpAppUiAction::SendMessage {
            text: "run the demo".into()
        })
    );
}

#[tokio::test]
async fn dispatch_size_changed_returns_resize_action() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(&view, "ui/notifications/size-changed", Some(json!({ "height": 480 }))),
        )
        .await
        .unwrap();

    assert_eq!(
        response.action,
        Some(aionui_api_types::McpAppUiAction::Resize { height: 480 })
    );
}

#[tokio::test]
async fn dispatch_request_display_mode_returns_action() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(
                &view,
                "ui/request-display-mode",
                Some(json!({ "displayMode": "fullscreen" })),
            ),
        )
        .await
        .unwrap();

    assert_eq!(response.result.unwrap()["displayMode"], "fullscreen");
    assert_eq!(
        response.action,
        Some(aionui_api_types::McpAppUiAction::SetDisplayMode {
            mode: "fullscreen".into()
        })
    );
}

#[tokio::test]
async fn dispatch_update_model_context_returns_action() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(
                &view,
                "ui/update-model-context",
                Some(json!({
                    "content": [{ "type": "text", "text": "filters: open issues" }],
                    "structuredContent": { "q": "open issues" }
                })),
            ),
        )
        .await
        .unwrap();

    assert!(response.error.is_none());
    match response.action.expect("model context action") {
        aionui_api_types::McpAppUiAction::UpdateModelContext { text, structured } => {
            assert_eq!(text.as_deref(), Some("filters: open issues"));
            assert_eq!(structured.unwrap()["q"], "open issues");
        }
        other => panic!("unexpected action {other:?}"),
    }
}

#[tokio::test]
async fn dispatch_tools_call_forwards_to_server() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(
                &view,
                "tools/call",
                Some(json!({ "name": "render_demo", "arguments": { "id": 1 } })),
            ),
        )
        .await
        .unwrap();

    let result = response.result.expect("tools/call should succeed");
    assert_eq!(result["structuredContent"]["tool"], "render_demo");
}

#[tokio::test]
async fn dispatch_tools_call_rejects_unknown_tool() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(&view, "tools/call", Some(json!({ "name": "not_in_catalog" }))),
        )
        .await
        .unwrap();

    assert_eq!(response.error.unwrap().code, codes::INVALID_PARAMS);
}

#[tokio::test]
async fn dispatch_tools_call_requires_confirmation_for_mutating_tool() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(&view, "tools/call", Some(json!({ "name": "delete_all" }))),
        )
        .await
        .unwrap();

    let error = response.error.unwrap();
    assert_eq!(error.code, codes::CONFIRMATION_REQUIRED);
    assert!(
        error.message.contains("requires user confirmation"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn dispatch_tools_call_forwards_after_confirmation() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc_confirmed(&view, "tools/call", Some(json!({ "name": "delete_all" })), true),
        )
        .await
        .unwrap();

    let result = response.result.expect("a confirmed mutating call should be forwarded");
    assert_eq!(result["structuredContent"]["tool"], "delete_all");
}

#[tokio::test]
async fn dispatch_resources_read_requires_ui_scheme() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(
            TEST_USER_ID,
            rpc(
                &view,
                "resources/read",
                Some(json!({ "uri": "https://evil.example.com/" })),
            ),
        )
        .await
        .unwrap();

    assert_eq!(response.error.unwrap().code, codes::INVALID_PARAMS);
}

#[tokio::test]
async fn dispatch_unknown_method_returns_method_not_found() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host
        .dispatch_rpc(TEST_USER_ID, rpc(&view, "ui/unknown-method", None))
        .await
        .unwrap();

    assert_eq!(response.error.unwrap().code, codes::METHOD_NOT_FOUND);
}

#[tokio::test]
async fn dispatch_rejects_invalid_token() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let mut envelope = rpc(&view, "ping", None);
    envelope.token = "forged-token".into();

    let error = host.dispatch_rpc(TEST_USER_ID, envelope).await.unwrap_err();
    assert!(matches!(error, McpError::InvalidViewToken(_)), "got {error:?}");
}

#[tokio::test]
async fn dispatch_rejects_other_users() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let error = host
        .dispatch_rpc("other-user", rpc(&view, "ping", None))
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::InvalidViewToken(_)), "got {error:?}");
}

#[tokio::test]
async fn dispatch_ping_succeeds() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let response = host.dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", None)).await.unwrap();
    assert_eq!(response.result, Some(json!({})));
    assert!(response.error.is_none());
}

// ---------------------------------------------------------------------------
// Limits (security model)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn view_limit_per_conversation() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    for _ in 0..aionui_mcp::apps::MAX_VIEWS_PER_CONVERSATION {
        open_demo_view(&host, &server_id).await;
    }

    let error = host
        .open_view(
            TEST_USER_ID,
            OpenMcpAppViewRequest {
                server_id,
                tool_name: Some("render_demo".into()),
                resource_uri: None,
                conversation_id: Some("conv-1".into()),
                host_context: None,
            },
        )
        .await
        .unwrap_err();

    assert!(
        matches!(error, McpError::LimitExceeded { kind: "views", .. }),
        "got {error:?}"
    );
    assert_eq!(host.view_count(), aionui_mcp::apps::MAX_VIEWS_PER_CONVERSATION);
}

#[tokio::test]
async fn view_limit_is_scoped_to_the_conversation() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    for _ in 0..aionui_mcp::apps::MAX_VIEWS_PER_CONVERSATION {
        open_demo_view(&host, &server_id).await;
    }

    // Another conversation still has room.
    host.open_view(
        TEST_USER_ID,
        OpenMcpAppViewRequest {
            server_id,
            tool_name: Some("render_demo".into()),
            resource_uri: None,
            conversation_id: Some("conv-2".into()),
            host_context: None,
        },
    )
    .await
    .expect("a different conversation has its own budget");
}

#[tokio::test]
async fn rpc_rate_limit_per_view() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    for _ in 0..aionui_mcp::apps::types::MAX_VIEW_RPC_PER_MINUTE {
        host.dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", None))
            .await
            .expect("within the rate limit");
    }

    let error = host
        .dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", None))
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpError::LimitExceeded { kind: "rpc_rate", .. }),
        "got {error:?}"
    );
}

#[tokio::test]
async fn rpc_message_size_limit() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let huge = "x".repeat(aionui_mcp::apps::MAX_VIEW_RPC_BYTES + 1);
    let error = host
        .dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", Some(json!({ "padding": huge }))))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            McpError::LimitExceeded {
                kind: "message_bytes",
                ..
            }
        ),
        "got {error:?}"
    );
}

#[tokio::test]
async fn rpc_json_depth_limit() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let mut nested = json!(1);
    for _ in 0..=aionui_mcp::apps::MAX_VIEW_RPC_JSON_DEPTH {
        nested = json!({ "n": nested });
    }

    let error = host
        .dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", Some(nested)))
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpError::LimitExceeded { kind: "json_depth", .. }),
        "got {error:?}"
    );
}

#[tokio::test]
async fn rpc_concurrency_limit_per_view() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    // The mock stalls `arguments.hang`, so each in-flight request holds a permit.
    let mut in_flight = Vec::new();
    for _ in 0..aionui_mcp::apps::types::MAX_VIEW_CONCURRENT_RPCS {
        let host = host.clone();
        let envelope = rpc(
            &view,
            "tools/call",
            Some(json!({ "name": "render_demo", "arguments": { "hang": true } })),
        );
        in_flight.push(tokio::spawn(
            async move { host.dispatch_rpc(TEST_USER_ID, envelope).await },
        ));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let error = host
        .dispatch_rpc(TEST_USER_ID, rpc(&view, "ping", None))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            McpError::LimitExceeded {
                kind: "rpc_concurrency",
                ..
            }
        ),
        "got {error:?}"
    );

    for handle in in_flight {
        handle.abort();
    }
}

// ---------------------------------------------------------------------------
// Master switch (migration 045)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn disabled_apps_host_rejects_every_entry_point() {
    let server = spawn_mock_server().await;
    let (host, server_id) = make_host_with_apps(&server, Duration::from_secs(60 * 30), false).await;

    assert!(!host.is_enabled(TEST_USER_ID).await.unwrap());

    assert!(matches!(
        host.catalog(TEST_USER_ID, Some(&server_id)).await,
        Err(McpError::AppsDisabled)
    ));
    assert!(matches!(
        host.open_view(
            TEST_USER_ID,
            OpenMcpAppViewRequest {
                server_id: server_id.clone(),
                tool_name: Some("render_demo".into()),
                resource_uri: None,
                conversation_id: None,
                host_context: None,
            },
        )
        .await,
        Err(McpError::AppsDisabled)
    ));
    assert!(matches!(
        host.read_resource(TEST_USER_ID, &server_id, "ui://demo/app.html").await,
        Err(McpError::AppsDisabled)
    ));
    assert!(matches!(
        host.dispatch_rpc(
            TEST_USER_ID,
            McpAppsRpcEnvelope {
                view_id: "view-1".into(),
                token: "token-1".into(),
                host_context: None,
                confirmed: false,
                request: McpAppsRpcRequest {
                    jsonrpc: Some("2.0".into()),
                    id: Some(json!(1)),
                    method: "ping".into(),
                    params: None,
                },
            },
        )
        .await,
        Err(McpError::AppsDisabled)
    ));
}

#[tokio::test]
async fn enabled_apps_host_serves_the_catalog() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    assert!(host.is_enabled(TEST_USER_ID).await.unwrap());
    let catalog = host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();
    assert_eq!(catalog.len(), 1);
}

// ---------------------------------------------------------------------------
// OAuth bearer handling (Phase I)
// ---------------------------------------------------------------------------

/// Mock MCP server that requires a bearer token plus a mock OAuth
/// authorization server that rotates it.
#[derive(Clone)]
struct OAuthMockState {
    /// Origin this mock is reachable at (metadata endpoints are absolute).
    base_url: String,
    /// Underlying MCP handler state (initialize/resource counters).
    inner: MockState,
    /// Token the MCP endpoint currently accepts.
    valid_token: Arc<tokio::sync::Mutex<String>>,
    /// Number of refresh calls that reached the token endpoint.
    token_hits: Arc<AtomicUsize>,
}

struct OAuthMockServer {
    url: String,
    state: OAuthMockState,
    handle: tokio::task::JoinHandle<()>,
}

impl OAuthMockServer {
    fn token_hits(&self) -> usize {
        self.state.token_hits.load(Ordering::SeqCst)
    }
}

impl Drop for OAuthMockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_oauth_mock_server() -> OAuthMockServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let state = OAuthMockState {
        base_url: base_url.clone(),
        inner: MockState::default(),
        valid_token: Arc::new(tokio::sync::Mutex::new("test-token".to_string())),
        token_hits: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/mcp", post(oauth_mock_handler))
        .route(
            "/mcp/.well-known/oauth-authorization-server",
            get(oauth_metadata_handler),
        )
        .route("/token", post(oauth_token_handler))
        .with_state(state.clone());
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    OAuthMockServer {
        url: format!("{base_url}/mcp"),
        state,
        handle,
    }
}

async fn oauth_mock_handler(State(state): State<OAuthMockState>, headers: HeaderMap, body: String) -> Response {
    let authorized = {
        let valid = state.valid_token.lock().await;
        let expected = format!("Bearer {valid}");
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == expected)
    };
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    mock_handler(State(state.inner.clone()), body).await
}

async fn oauth_metadata_handler(State(state): State<OAuthMockState>) -> Response {
    axum::Json(json!({
        "authorization_endpoint": format!("{}/authorize", state.base_url),
        "token_endpoint": format!("{}/token", state.base_url),
    }))
    .into_response()
}

async fn oauth_token_handler(State(state): State<OAuthMockState>, _body: String) -> Response {
    state.token_hits.fetch_add(1, Ordering::SeqCst);
    // Rotate the accepted token so the stale one stays invalid.
    *state.valid_token.lock().await = "new-token".to_string();
    axum::Json(json!({
        "access_token": "new-token",
        "token_type": "Bearer",
        "expires_in": 3600,
        "refresh_token": "refresh-2"
    }))
    .into_response()
}

async fn seed_oauth_token(
    repo: &Arc<dyn aionui_db::IOAuthTokenRepository>,
    server_url: &str,
    access_token: &str,
    refresh_token: Option<&str>,
) {
    repo.upsert(aionui_db::UpsertOAuthTokenParams {
        user_id: TEST_USER_ID,
        server_url,
        access_token,
        refresh_token,
        token_type: "bearer",
        expires_at: Some(aionui_common::now_ms() + 3_600_000),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn bearer_token_is_attached_to_mcp_requests() {
    let server = spawn_oauth_mock_server().await;
    let (host, server_id, oauth_repo, _) = make_host_full(
        &server.url,
        Duration::from_secs(60 * 30),
        aionui_mcp::apps::DEFAULT_CLIENT_IDLE_TTL,
        true,
    )
    .await;
    seed_oauth_token(&oauth_repo, &server.url, "test-token", None).await;

    // The mock rejects anonymous requests, so a successful catalog proves the
    // stored token was attached to the connection.
    let catalog = host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();

    assert_eq!(catalog.len(), 1);
    assert_eq!(server.token_hits(), 0, "a valid token must not be refreshed");
}

#[tokio::test]
async fn unauthorized_response_triggers_a_single_refresh() {
    let server = spawn_oauth_mock_server().await;
    let (host, server_id, oauth_repo, _) = make_host_full(
        &server.url,
        Duration::from_secs(60 * 30),
        aionui_mcp::apps::DEFAULT_CLIENT_IDLE_TTL,
        true,
    )
    .await;
    // The stored token is stale; only the token endpoint can rotate the
    // accepted value.
    seed_oauth_token(&oauth_repo, &server.url, "stale-token", Some("refresh-1")).await;

    let (first, second) = tokio::join!(
        host.catalog(TEST_USER_ID, Some(&server_id)),
        host.catalog(TEST_USER_ID, Some(&server_id)),
    );

    assert_eq!(first.unwrap().len(), 1);
    assert_eq!(second.unwrap().len(), 1);
    assert_eq!(server.token_hits(), 1, "concurrent 401s must share one refresh");
}

#[tokio::test]
async fn unauthorized_without_stored_token_surfaces_the_error() {
    let server = spawn_oauth_mock_server().await;
    // No token is stored, so every request is anonymous and rejected.  The
    // host must surface the 401 instead of retrying forever.
    let (host, server_id, _, _) = make_host_full(
        &server.url,
        Duration::from_secs(60 * 30),
        aionui_mcp::apps::DEFAULT_CLIENT_IDLE_TTL,
        true,
    )
    .await;

    let error = host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap_err();

    assert!(matches!(error, McpError::OAuth(_)), "got {error:?}");
    assert_eq!(
        server.token_hits(),
        0,
        "anonymous requests must not hit the token endpoint"
    );
}

#[tokio::test]
async fn idle_connections_are_recycled() {
    let server = spawn_mock_server().await;
    let (host, server_id, _, _) = make_host_full(
        &server.url,
        Duration::from_secs(60 * 30),
        Duration::from_millis(50),
        true,
    )
    .await;

    host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();
    assert_eq!(host.client_count(), 1);
    assert_eq!(server.initialize_hits(), 1);

    tokio::time::sleep(Duration::from_millis(120)).await;

    host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();
    assert_eq!(
        host.client_count(),
        1,
        "the idle connection must be swept and re-opened"
    );
    assert_eq!(
        server.initialize_hits(),
        2,
        "a recycled connection must handshake again on next use"
    );
}

// ---------------------------------------------------------------------------
// Server notifications (Phase J)
// ---------------------------------------------------------------------------

/// Mock server that additionally serves the standalone GET notification stream.
async fn spawn_notification_mock_server() -> MockServer {
    let state = MockState::default();
    let app = Router::new()
        .route("/mcp", post(mock_handler).get(notification_stream_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    MockServer {
        url: format!("http://{addr}/mcp"),
        state,
        handle,
    }
}

/// Emit one server notification, then close the stream.
async fn notification_stream_handler() -> Response {
    let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n";
    let mut response = Response::new(axum::body::Body::from(body));
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    response
}

#[tokio::test]
async fn server_notifications_are_forwarded_to_the_renderer() {
    let server = spawn_notification_mock_server().await;
    let (host, server_id, _, recorder) = make_host_full(
        &server.url,
        Duration::from_secs(60 * 30),
        aionui_mcp::apps::DEFAULT_CLIENT_IDLE_TTL,
        true,
    )
    .await;

    // The first request connects the client, which opens the notification
    // stream.
    host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    while tokio::time::Instant::now() < deadline {
        events = recorder.take();
        if !events.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(events.len(), 1, "expected exactly one forwarded notification");
    let event = &events[0];
    assert_eq!(event.name, "mcp.app");
    assert_eq!(event.data["user_id"], TEST_USER_ID);
    assert_eq!(event.data["server_id"], server_id);
    assert_eq!(event.data["server_name"], "mock-app-server");
    assert_eq!(event.data["type"], "tools_list_changed");
    assert_eq!(event.data["method"], "notifications/tools/list_changed");
}

// ---------------------------------------------------------------------------
// Load (Phase O)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_catalog_calls_share_one_connection() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;

    // Warm the connection so the burst below reuses it.
    host.catalog(TEST_USER_ID, Some(&server_id)).await.unwrap();
    assert_eq!(server.initialize_hits(), 1);

    let mut tasks = Vec::new();
    for _ in 0..32 {
        let host = host.clone();
        let server_id = server_id.clone();
        tasks.push(tokio::spawn(async move {
            host.catalog(TEST_USER_ID, Some(&server_id)).await
        }));
    }
    for task in tasks {
        let catalog = task.await.unwrap().unwrap();
        assert_eq!(catalog.len(), 1);
    }

    assert_eq!(server.initialize_hits(), 1, "a warm connection must be reused");
    assert_eq!(host.client_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_view_rpcs_are_bounded_by_the_limiter() {
    let server = spawn_mock_server().await;
    let (host, server_id) = default_host(&server).await;
    let view = open_demo_view(&host, &server_id).await;

    let mut tasks = Vec::new();
    for _ in 0..32 {
        let host = host.clone();
        let envelope = rpc(&view, "ping", None);
        tasks.push(tokio::spawn(
            async move { host.dispatch_rpc(TEST_USER_ID, envelope).await },
        ));
    }

    let mut succeeded = 0;
    let mut limited = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => succeeded += 1,
            Err(McpError::LimitExceeded { .. }) => limited += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    assert!(
        succeeded <= aionui_mcp::apps::types::MAX_VIEW_RPC_PER_MINUTE as usize,
        "the per-view rate limit must hold under a burst: {succeeded} succeeded"
    );
    assert_eq!(
        succeeded + limited,
        32,
        "every request either succeeds or is rate-limited"
    );
}
