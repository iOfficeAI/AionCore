#![allow(clippy::disallowed_types)]

use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};

use aionui_api_types::{
    ApiResponse, BatchImportMcpServersRequest, CreateMcpServerRequest, DetectedMcpServerResponse, ErrorResponse,
    McpAppDescriptor, McpAppResourceResponse, McpAppsRpcEnvelope, McpAppsRpcResponse, McpConnectionTestErrorCode,
    McpServerResponse, OAuthCheckStatusRequest, OAuthLoginRequest, OAuthLoginResponse, OAuthLogoutRequest,
    OAuthStatusResponse, OpenMcpAppViewRequest, OpenMcpAppViewResponse, TestMcpConnectionRequest,
    UpdateMcpServerRequest,
};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;

use crate::apps::McpAppsHost;
use crate::connection_test::McpConnectionTestService;
use crate::error::McpError;
use crate::oauth_service::McpOAuthService;
use crate::service::McpConfigService;
use crate::sync_service::McpSyncService;
use crate::types::McpServerTransport;

impl From<McpError> for ApiError {
    fn from(err: McpError) -> Self {
        match err {
            McpError::NotFound(msg) => ApiError::NotFound(msg),
            McpError::Conflict(msg) => ApiError::Conflict(msg),
            McpError::InvalidEdit(msg) => ApiError::BadRequest(msg),
            McpError::InvalidTransport(msg) => ApiError::BadRequest(msg),
            McpError::AgentNotInstalled(msg) => ApiError::BadRequest(msg),
            McpError::AgentOperationFailed(msg) => ApiError::Internal(msg),
            McpError::ConnectionFailed(msg) => ApiError::BadGateway(msg),
            McpError::OAuth(msg) => ApiError::Internal(format!("OAuth error: {msg}")),
            McpError::AppNotFound(msg) => ApiError::NotFound(msg),
            McpError::AppsDisabled => ApiError::NotFound("MCP Apps is disabled in settings".to_owned()),
            McpError::InvalidViewToken(msg) => ApiError::Forbidden(msg),
            McpError::UnsupportedMime(msg) => ApiError::UnsupportedMediaType(msg),
            McpError::UnsupportedScheme(msg) => ApiError::BadRequest(format!("unsupported resource scheme: {msg}")),
            McpError::ResourceTooLarge { limit, actual } => {
                ApiError::PayloadTooLarge(format!("resource is {actual} bytes, limit is {limit} bytes"))
            }
            McpError::ToolNotAllowed(msg) => ApiError::Forbidden(msg),
            McpError::UpstreamTimeout(msg) => ApiError::BadGateway(format!("upstream timeout: {msg}")),
            McpError::OpenLinkDenied(msg) => ApiError::Forbidden(msg),
            McpError::LimitExceeded { kind, limit } => ApiError::coded(
                StatusCode::TOO_MANY_REQUESTS,
                "MCP_APPS_LIMIT_EXCEEDED",
                format!("MCP Apps limit exceeded: {kind} (limit {limit})"),
                Some(serde_json::json!({ "kind": kind, "limit": limit })),
            ),
            McpError::Rpc { code, message, .. } => ApiError::BadGateway(format!("MCP RPC error {code}: {message}")),
            McpError::Database(db_err) => ApiError::Internal(db_err.to_string()),
            McpError::Json(e) => ApiError::Internal(format!("JSON error: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Router state
// ---------------------------------------------------------------------------

/// Shared state for MCP route handlers.
#[derive(Clone)]
pub struct McpRouterState {
    pub config_service: McpConfigService,
    pub sync_service: McpSyncService,
    pub connection_test_service: McpConnectionTestService,
    pub oauth_service: McpOAuthService,
    pub apps_host: McpAppsHost,
}

// ---------------------------------------------------------------------------
// Router builder
// ---------------------------------------------------------------------------

/// Build the MCP router with all `/api/mcp/*` routes.
///
/// Includes CRUD routes, agent config detection, connection tests, OAuth,
/// and the MCP Apps host endpoints.  All routes require authentication
/// (applied by the caller).
pub fn mcp_routes(state: McpRouterState) -> Router {
    Router::new()
        .route("/api/mcp/servers", get(list_servers).post(add_server))
        .route("/api/mcp/servers/import", post(batch_import))
        .route(
            "/api/mcp/servers/{id}",
            get(get_server).put(edit_server).delete(delete_server),
        )
        .route("/api/mcp/servers/{id}/toggle", post(toggle_server))
        // Connection test route
        .route("/api/mcp/test-connection", post(test_connection))
        // Agent config discovery route
        .route("/api/mcp/agent-configs", get(get_agent_configs))
        // OAuth routes
        .route("/api/mcp/oauth/check-status", post(oauth_check_status))
        .route("/api/mcp/oauth/login", post(oauth_login))
        .route("/api/mcp/oauth/logout", post(oauth_logout))
        .route("/api/mcp/oauth/authenticated", get(oauth_authenticated))
        // MCP Apps host routes
        .route("/api/mcp/apps/catalog", get(apps_catalog))
        .route("/api/mcp/apps/view", post(open_app_view))
        .route("/api/mcp/apps/resource", get(apps_resource))
        .route("/api/mcp/apps/rpc", post(apps_rpc))
        .route("/api/mcp/apps/view/{view_id}", delete(close_app_view))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// CRUD Handlers
// ---------------------------------------------------------------------------

/// `GET /api/mcp/servers` — list all MCP servers.
async fn list_servers(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<Vec<McpServerResponse>>>, ApiError> {
    let servers = state
        .config_service
        .list_servers(&user.id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(servers)))
}

/// `GET /api/mcp/servers/:id` — get a single MCP server.
async fn get_server(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<McpServerResponse>>, ApiError> {
    let server = state
        .config_service
        .get_server(&user.id, &id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(server)))
}

/// `POST /api/mcp/servers` — create (or upsert by name) an MCP server.
async fn add_server(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<CreateMcpServerRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<McpServerResponse>>), ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let server = state
        .config_service
        .add_server(&user.id, req)
        .await
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(server))))
}

/// `PUT /api/mcp/servers/:id` — partial update an MCP server.
async fn edit_server(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<UpdateMcpServerRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<McpServerResponse>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let server = state
        .config_service
        .edit_server(&user.id, &id, req)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(server)))
}

/// `DELETE /api/mcp/servers/:id` — delete an MCP server.
async fn delete_server(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state
        .config_service
        .delete_server(&user.id, &id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::success()))
}

/// `POST /api/mcp/servers/:id/toggle` — toggle enabled state.
async fn toggle_server(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<McpServerResponse>>, ApiError> {
    let server = state
        .config_service
        .toggle_server(&user.id, &id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(server)))
}

/// `POST /api/mcp/servers/import` — batch import MCP servers.
async fn batch_import(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<BatchImportMcpServersRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<Vec<McpServerResponse>>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let servers = state
        .config_service
        .batch_import(&user.id, req)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(servers)))
}

// ---------------------------------------------------------------------------
// Connection Test Handler
// ---------------------------------------------------------------------------

/// `POST /api/mcp/test-connection` — test MCP server connectivity.
///
/// Creates a temporary MCP client, connects, lists tools, and closes.
async fn test_connection(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<TestMcpConnectionRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let transport = McpServerTransport::from(req.transport);
    let result = state
        .connection_test_service
        .test_connection_with_runtime_scope(
            &req.name,
            &transport,
            Some(&user.id),
            req.runtime_scope_id.as_deref().or(req.id.as_deref()),
        )
        .await;
    if let Some(server_id) = req.id.as_deref() {
        state
            .config_service
            .persist_test_result(&user.id, server_id, &result)
            .await
            .map_err(ApiError::from)?;
    }
    if result.success || result.needs_auth == Some(true) {
        return Ok(Json(ApiResponse::ok(result)).into_response());
    }

    let status = result
        .code
        .map(connection_test_failure_status)
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let error = result
        .error
        .clone()
        .unwrap_or_else(|| "MCP connection test failed".to_string());
    let code = result
        .code
        .map(McpConnectionTestErrorCode::as_str)
        .unwrap_or("MCP_CONNECTION_FAILED");

    Ok((
        status,
        Json(ErrorResponse::new_with_details(error, code, result.details.clone())),
    )
        .into_response())
}

fn connection_test_failure_status(code: McpConnectionTestErrorCode) -> StatusCode {
    match code {
        McpConnectionTestErrorCode::CommandNotFound
        | McpConnectionTestErrorCode::CommandPermissionDenied
        | McpConnectionTestErrorCode::CommandStartFailed => StatusCode::UNPROCESSABLE_ENTITY,
        McpConnectionTestErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        McpConnectionTestErrorCode::ConnectionFailed
        | McpConnectionTestErrorCode::HttpError
        | McpConnectionTestErrorCode::RpcError
        | McpConnectionTestErrorCode::ProtocolError => StatusCode::BAD_GATEWAY,
    }
}

// ---------------------------------------------------------------------------
// Agent Sync Handlers
// ---------------------------------------------------------------------------

/// `GET /api/mcp/agent-configs` — scan all installed Agent CLIs
/// and return their current MCP server configurations.
async fn get_agent_configs(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<Vec<DetectedMcpServerResponse>>>, ApiError> {
    let configs = state
        .sync_service
        .get_agent_configs(&user.id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(configs)))
}

// ---------------------------------------------------------------------------
// OAuth Handlers
// ---------------------------------------------------------------------------

/// `POST /api/mcp/oauth/check-status` — check OAuth authentication status.
async fn oauth_check_status(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<OAuthCheckStatusRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<OAuthStatusResponse>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let status = state
        .oauth_service
        .check_oauth_status(&user.id, &req.server_url)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(status)))
}

/// `POST /api/mcp/oauth/login` — start OAuth PKCE login flow.
///
/// Discovers endpoints, opens the browser for authorization, waits for
/// the callback, and exchanges the code for tokens.
async fn oauth_login(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<OAuthLoginRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<OAuthLoginResponse>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let result = state
        .oauth_service
        .login(&user.id, &req.server_url)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

/// `POST /api/mcp/oauth/logout` — delete stored OAuth token.
async fn oauth_logout(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<OAuthLogoutRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    state
        .oauth_service
        .logout(&user.id, &req.server_url)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::success()))
}

/// `GET /api/mcp/oauth/authenticated` — list server URLs with stored tokens.
async fn oauth_authenticated(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<Vec<String>>>, ApiError> {
    let urls = state
        .oauth_service
        .get_authenticated_servers(&user.id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(urls)))
}

// ---------------------------------------------------------------------------
// MCP Apps handlers
// ---------------------------------------------------------------------------

/// `GET /api/mcp/apps/catalog` — list MCP apps exposed by the user's servers.
#[derive(Debug, serde::Deserialize)]
struct AppsCatalogQuery {
    #[serde(default)]
    server_id: Option<String>,
    /// Accepted for future per-conversation filtering; unused in P1.
    #[serde(default, rename = "conversation_id")]
    _conversation_id: Option<String>,
}

async fn apps_catalog(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<AppsCatalogQuery>,
) -> Result<Json<ApiResponse<Vec<McpAppDescriptor>>>, ApiError> {
    let descriptors = state
        .apps_host
        .catalog(&user.id, query.server_id.as_deref())
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(descriptors)))
}

/// `POST /api/mcp/apps/view` — open a view bound to one MCP app.
async fn open_app_view(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<OpenMcpAppViewRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<OpenMcpAppViewResponse>>), ApiError> {
    let Json(request) = body.map_err(ApiError::from)?;
    let view = state
        .apps_host
        .open_view(&user.id, request)
        .await
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(view))))
}

/// `GET /api/mcp/apps/resource?server_id=..&uri=..` — read a `ui://` resource.
#[derive(Debug, serde::Deserialize)]
struct AppsResourceQuery {
    server_id: String,
    uri: String,
}

async fn apps_resource(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<AppsResourceQuery>,
) -> Result<Json<ApiResponse<McpAppResourceResponse>>, ApiError> {
    let resource = state
        .apps_host
        .read_resource(&user.id, &query.server_id, &query.uri)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(resource)))
}

/// `POST /api/mcp/apps/rpc` — dispatch one view JSON-RPC request.
async fn apps_rpc(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<McpAppsRpcEnvelope>, JsonRejection>,
) -> Result<Json<ApiResponse<McpAppsRpcResponse>>, ApiError> {
    let Json(envelope) = body.map_err(ApiError::from)?;
    let response = state
        .apps_host
        .dispatch_rpc(&user.id, envelope)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(response)))
}

/// `DELETE /api/mcp/apps/view/{view_id}` — close a view.
async fn close_app_view(
    State(state): State<McpRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(view_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.apps_host.close_view(&user.id, &view_id).map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod error_mapping_tests {
    use super::*;

    #[test]
    fn not_found_maps_to_app_not_found() {
        let err = ApiError::from(McpError::NotFound("mcp_123".into()));
        assert!(matches!(err, ApiError::NotFound(msg) if msg == "mcp_123"));
    }

    #[test]
    fn conflict_maps_to_app_conflict() {
        let err = ApiError::from(McpError::Conflict("test-server".into()));
        assert!(matches!(err, ApiError::Conflict(_)));
    }

    #[test]
    fn invalid_transport_maps_to_bad_request() {
        let err = ApiError::from(McpError::InvalidTransport("missing command".into()));
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[test]
    fn invalid_edit_maps_to_bad_request() {
        let err = ApiError::from(McpError::InvalidEdit("rename forbidden".into()));
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[test]
    fn agent_not_installed_maps_to_bad_request() {
        let err = ApiError::from(McpError::AgentNotInstalled("claude".into()));
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[test]
    fn agent_operation_failed_maps_to_internal() {
        let err = ApiError::from(McpError::AgentOperationFailed("exit code 1".into()));
        assert!(matches!(err, ApiError::Internal(_)));
    }

    #[test]
    fn connection_failed_maps_to_bad_gateway() {
        let err = ApiError::from(McpError::ConnectionFailed("timeout".into()));
        assert!(matches!(err, ApiError::BadGateway(_)));
    }

    #[test]
    fn oauth_maps_to_internal() {
        let err = ApiError::from(McpError::OAuth("discovery failed".into()));
        assert!(matches!(err, ApiError::Internal(_)));
    }

    #[test]
    fn json_error_maps_to_internal() {
        let json_err = serde_json::from_str::<serde_json::Value>("invalid").unwrap_err();
        let err = ApiError::from(McpError::Json(json_err));
        assert!(matches!(err, ApiError::Internal(_)));
    }

    #[test]
    fn app_not_found_maps_to_not_found() {
        let err = ApiError::from(McpError::AppNotFound("ui://demo/app.html".into()));
        assert!(matches!(err, ApiError::NotFound(_)));
    }

    #[test]
    fn invalid_view_token_maps_to_forbidden() {
        let err = ApiError::from(McpError::InvalidViewToken("view_1".into()));
        assert!(matches!(err, ApiError::Forbidden(_)));
    }

    #[test]
    fn unsupported_mime_maps_to_unsupported_media_type() {
        let err = ApiError::from(McpError::UnsupportedMime("text/plain".into()));
        assert!(matches!(err, ApiError::UnsupportedMediaType(_)));
    }

    #[test]
    fn unsupported_scheme_maps_to_bad_request() {
        let err = ApiError::from(McpError::UnsupportedScheme("https://evil.example.com".into()));
        assert!(matches!(err, ApiError::BadRequest(message) if message.contains("scheme")));
    }

    #[test]
    fn resource_too_large_maps_to_payload_too_large() {
        let err = ApiError::from(McpError::ResourceTooLarge { limit: 10, actual: 11 });
        assert!(matches!(err, ApiError::PayloadTooLarge(_)));
    }

    #[test]
    fn tool_not_allowed_maps_to_forbidden() {
        let err = ApiError::from(McpError::ToolNotAllowed("delete_all".into()));
        assert!(matches!(err, ApiError::Forbidden(_)));
    }

    #[test]
    fn upstream_timeout_maps_to_bad_gateway() {
        let err = ApiError::from(McpError::UpstreamTimeout("tools/call".into()));
        assert!(matches!(err, ApiError::BadGateway(_)));
    }

    #[test]
    fn open_link_denied_maps_to_forbidden() {
        let err = ApiError::from(McpError::OpenLinkDenied("host mismatch".into()));
        assert!(matches!(err, ApiError::Forbidden(_)));
    }

    #[test]
    fn rpc_error_maps_to_bad_gateway_with_code() {
        let err = ApiError::from(McpError::Rpc {
            code: -32601,
            message: "method not found".into(),
            data: None,
        });
        assert!(matches!(err, ApiError::BadGateway(message) if message.contains("-32601")));
    }
}
