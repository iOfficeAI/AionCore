//! Long-lived MCP client used by the MCP Apps host.
//!
//! Supports the HTTP (Streamable HTTP), SSE, and stdio transports.  Each
//! transport keeps its connection open across requests, correlates JSON-RPC
//! responses by request id, applies a per-request timeout, and maps
//! transport failures onto [`McpError`].  Server notifications are forwarded
//! to a broadcast channel the host relays to the renderer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{RwLock, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::error::McpError;
use crate::oauth_service::McpOAuthService;
use crate::types::McpServerTransport;
use crate::wire::{
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, SseEvent, build_http_headers, read_sse_events,
    wait_for_endpoint,
};

mod stdio;

use stdio::{StdioTransport, connect_stdio};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Protocol revision advertised by the AionUi MCP client.
///
/// MCP negotiates down: a server that only knows an older revision replies
/// with the revision it supports, and the client accepts it.  This is the
/// newest baseline implemented by the reference MCP / MCP Apps servers.
pub const CLIENT_PROTOCOL_VERSION: &str = "2025-06-18";

const JSONRPC_VERSION: &str = "2.0";
const CLIENT_NAME: &str = "aionui-core";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for best-effort cleanup calls (cancel notification, session
/// termination) that must never block the caller for long.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
/// Time allowed to establish the standalone notification stream; servers that
/// do not implement it answer 405 immediately, so this only bounds stalls.
const NOTIFICATION_STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_ID_HEADER: &str = "mcp-session-id";
const MCP_APPS_UI_EXTENSION: &str = "io.modelcontextprotocol/ui";

// ---------------------------------------------------------------------------
// Server notifications — pushed from the server to the client
// ---------------------------------------------------------------------------

/// A server-initiated JSON-RPC notification (no id, no response expected).
///
/// MCP servers use these to announce catalog/resource changes
/// (`notifications/tools/list_changed`, `notifications/resources/updated`) and
/// free-form log messages (`notifications/message`).
#[derive(Debug, Clone, PartialEq)]
pub struct ServerNotification {
    pub method: String,
    pub params: Option<Value>,
}

/// Optional behavior attached to a connection.
#[derive(Clone, Default)]
pub struct McpClientOptions {
    /// OAuth context; requests rotate the bearer token on 401 and retry once.
    pub auth: Option<McpAuth>,
    /// Server notifications are forwarded here; `None` drops them.
    pub notifications: Option<broadcast::Sender<ServerNotification>>,
}

// ---------------------------------------------------------------------------
// McpClientInfo — initialize handshake result
// ---------------------------------------------------------------------------

/// Result of the MCP `initialize` handshake, preserved verbatim.
#[derive(Debug, Clone, PartialEq)]
pub struct McpClientInfo {
    /// Protocol revision chosen by the server.
    pub protocol_version: String,
    /// Raw `capabilities` object from the initialize result.
    pub capabilities: Value,
    /// Raw `serverInfo` object, if the server sent one.
    pub server_info: Option<Value>,
    /// Complete initialize result, for callers that need unknown fields.
    pub raw: Value,
}

impl McpClientInfo {
    fn from_initialize_result(result: Value) -> Result<Self, McpError> {
        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::ConnectionFailed("initialize response is missing protocolVersion".into()))?
            .to_owned();
        Ok(Self {
            protocol_version,
            capabilities: result
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
            server_info: result.get("serverInfo").cloned(),
            raw: result,
        })
    }

    /// Returns `true` when the server advertises the MCP Apps UI extension.
    ///
    /// Servers declare it under `capabilities.extensions` (2026-07-28+ handshake)
    /// or `capabilities.experimental` (legacy 2025-11-25 handshake).  The
    /// legacy handshake drops unknown capability fields, so a missing extension
    /// does not mean the server has no UI tools — tool-level `_meta.ui` remains
    /// authoritative.
    pub fn supports_ui_extension(&self) -> bool {
        let has_extension = |slot: &str| {
            self.capabilities
                .get(slot)
                .and_then(|value| value.get(MCP_APPS_UI_EXTENSION))
                .is_some()
        };
        has_extension("extensions") || has_extension("experimental")
    }
}

// ---------------------------------------------------------------------------
// McpAuth — OAuth bearer token for one connection
// ---------------------------------------------------------------------------

/// OAuth context attached to a connection.
///
/// The bearer token is read on every request, so a refresh performed through
/// any clone takes effect immediately.  Refreshes are serialized per
/// `(user, server_url)` by [`McpOAuthService`], so concurrent views sharing a
/// connection trigger at most one refresh.
#[derive(Clone)]
pub struct McpAuth {
    oauth: McpOAuthService,
    user_id: String,
    server_url: String,
    /// Token currently attached to the transport headers.
    token: Arc<RwLock<Option<String>>>,
}

impl McpAuth {
    pub fn new(
        oauth: McpOAuthService,
        user_id: impl Into<String>,
        server_url: impl Into<String>,
        token: String,
    ) -> Self {
        Self {
            oauth,
            user_id: user_id.into(),
            server_url: server_url.into(),
            token: Arc::new(RwLock::new(Some(token))),
        }
    }

    async fn current_token(&self) -> Option<String> {
        self.token.read().await.clone()
    }

    async fn replace_token(&self, token: Option<String>) {
        *self.token.write().await = token;
    }
}

/// Build request headers with the current bearer token attached.
async fn auth_headers(base: &HeaderMap, auth: Option<&McpAuth>) -> HeaderMap {
    let mut headers = base.clone();
    if let Some(auth) = auth
        && let Some(token) = auth.current_token().await
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        headers.insert(AUTHORIZATION, value);
    }
    headers
}

/// Rotate the bearer token after a 401.
///
/// Returns `false` when the connection is anonymous or the token could not be
/// rotated, in which case the caller surfaces the original 401.
async fn refresh_auth_token(auth: Option<&McpAuth>) -> Result<bool, McpError> {
    let Some(auth) = auth else { return Ok(false) };
    let Some(stale) = auth.current_token().await else {
        return Ok(false);
    };
    match auth
        .oauth
        .refresh_after_unauthorized(&auth.user_id, &auth.server_url, Some(&stale))
        .await?
    {
        Some(token) => {
            auth.replace_token(Some(token)).await;
            Ok(true)
        }
        None => Ok(false),
    }
}

// ---------------------------------------------------------------------------
// McpClient
// ---------------------------------------------------------------------------

type PendingResponses = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, JsonRpcError>>>>>;

/// A long-lived MCP connection.
///
/// Cloning is cheap: every clone shares the same connection, request-id
/// space, and background reader.  Dropping the last clone aborts the reader.
#[derive(Clone)]
pub struct McpClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    next_id: AtomicU64,
    timeout: Duration,
    info: McpClientInfo,
    transport: Transport,
    /// OAuth context; requests rotate the bearer token on 401 and retry once.
    auth: Option<McpAuth>,
}

enum Transport {
    Http(HttpTransport),
    Sse(SseTransport),
    Stdio(StdioTransport),
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let transport = match &self.inner.transport {
            Transport::Http(_) => "http",
            Transport::Sse(_) => "sse",
            Transport::Stdio(_) => "stdio",
        };
        f.debug_struct("McpClient")
            .field("transport", &transport)
            .field("protocol_version", &self.inner.info.protocol_version)
            .finish()
    }
}

impl McpClient {
    /// Connect to an MCP server and complete the `initialize` handshake.
    pub async fn connect(http_client: reqwest::Client, transport: &McpServerTransport) -> Result<Self, McpError> {
        Self::connect_with_timeout(http_client, transport, DEFAULT_TIMEOUT).await
    }

    /// Connect with an explicit handshake timeout (tests use short values).
    pub async fn connect_with_timeout(
        http_client: reqwest::Client,
        transport: &McpServerTransport,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        Self::connect_impl(http_client, transport, timeout, McpClientOptions::default()).await
    }

    /// Connect with OAuth and notification options attached.
    ///
    /// A 401 during the `initialize` handshake refreshes the bearer token and
    /// retries the handshake once.
    pub async fn connect_with_options(
        http_client: reqwest::Client,
        transport: &McpServerTransport,
        options: McpClientOptions,
    ) -> Result<Self, McpError> {
        Self::connect_impl(http_client, transport, DEFAULT_TIMEOUT, options).await
    }

    async fn connect_impl(
        http_client: reqwest::Client,
        transport: &McpServerTransport,
        timeout: Duration,
        options: McpClientOptions,
    ) -> Result<Self, McpError> {
        let (transport, info) = match connect_transport(
            &http_client,
            transport,
            timeout,
            options.auth.as_ref(),
            options.notifications.clone(),
        )
        .await
        {
            Err(McpError::OAuth(reason)) => {
                // A 401 during initialize usually means the stored token
                // expired; rotate it and retry the handshake once.
                if !refresh_auth_token(options.auth.as_ref()).await? {
                    return Err(McpError::OAuth(reason));
                }
                connect_transport(
                    &http_client,
                    transport,
                    timeout,
                    options.auth.as_ref(),
                    options.notifications.clone(),
                )
                .await?
            }
            other => other?,
        };
        Ok(Self {
            inner: Arc::new(ClientInner {
                // Request id 1 is consumed by `initialize`.
                next_id: AtomicU64::new(2),
                timeout,
                info,
                transport,
                auth: options.auth,
            }),
        })
    }

    /// Initialize handshake result.
    pub fn info(&self) -> &McpClientInfo {
        &self.inner.info
    }

    /// Protocol revision chosen by the server.
    pub fn protocol_version(&self) -> &str {
        &self.inner.info.protocol_version
    }

    /// Raw server capabilities from the initialize result.
    pub fn capabilities(&self) -> &Value {
        &self.inner.info.capabilities
    }

    /// Raw `serverInfo` from the initialize result, if present.
    pub fn server_info(&self) -> Option<&Value> {
        self.inner.info.server_info.as_ref()
    }

    /// Whether the underlying connection is still usable.
    ///
    /// HTTP connections are stateless; SSE and stdio report `false` once the
    /// stream ends or the child process exits.
    pub fn is_connected(&self) -> bool {
        match &self.inner.transport {
            Transport::Http(_) => true,
            Transport::Sse(transport) => !transport.closed.load(Ordering::SeqCst),
            Transport::Stdio(transport) => transport.is_connected(),
        }
    }

    /// Send a JSON-RPC request and wait for its response.
    ///
    /// A 401 rotates the bearer token through the OAuth service and replays
    /// the request once.  Returns the raw `result` value on success and a
    /// mapped [`McpError`] otherwise.  Each attempt has a hard timeout; a
    /// timed-out SSE request is cancelled upstream via
    /// `notifications/cancelled`.
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, McpError> {
        match self.request_once(method, params.clone()).await {
            Err(McpError::OAuth(reason)) => {
                if refresh_auth_token(self.inner.auth.as_ref()).await? {
                    self.request_once(method, params).await
                } else {
                    Err(McpError::OAuth(reason))
                }
            }
            other => other,
        }
    }

    async fn request_once(&self, method: &str, params: Option<Value>) -> Result<Value, McpError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        match &self.inner.transport {
            Transport::Http(transport) => {
                let body = JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION,
                    id,
                    method: method.to_owned(),
                    params,
                };
                let response = tokio::time::timeout(self.inner.timeout, transport.send_and_parse(&body))
                    .await
                    .map_err(|_| McpError::UpstreamTimeout(method.to_owned()))??;
                response_to_result(response)
            }
            Transport::Sse(transport) => transport.request(id, method, params, self.inner.timeout).await,
            Transport::Stdio(transport) => transport.request(id, method, params, self.inner.timeout).await,
        }
    }

    /// Send a JSON-RPC notification (no response is expected).
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let body = JsonRpcNotification {
            jsonrpc: JSONRPC_VERSION,
            method: method.to_owned(),
            params,
        };
        let send = async {
            match &self.inner.transport {
                Transport::Http(transport) => transport.notify(&body).await,
                Transport::Sse(transport) => transport.post(&body).await,
                Transport::Stdio(transport) => transport.notify(&body).await,
            }
        };
        tokio::time::timeout(self.inner.timeout, send)
            .await
            .map_err(|_| McpError::UpstreamTimeout(method.to_owned()))?
    }

    /// Close the connection.
    ///
    /// For SSE this aborts the background reader and fails in-flight requests;
    /// for HTTP it terminates the server session (best effort); for stdio it
    /// closes stdin and kills the child process.
    pub async fn close(&self) {
        match &self.inner.transport {
            Transport::Http(transport) => transport.shutdown().await,
            Transport::Sse(transport) => transport.shutdown(),
            Transport::Stdio(transport) => transport.shutdown().await,
        }
    }
}

/// Open the transport for a server and complete the `initialize` handshake.
async fn connect_transport(
    http_client: &reqwest::Client,
    transport: &McpServerTransport,
    timeout: Duration,
    auth: Option<&McpAuth>,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> Result<(Transport, McpClientInfo), McpError> {
    match transport {
        McpServerTransport::Http { url, headers } => {
            connect_http(http_client, url, headers, timeout, auth, notifications).await
        }
        McpServerTransport::Sse { url, headers } => {
            connect_sse(http_client, url, headers, timeout, auth, notifications).await
        }
        McpServerTransport::Stdio { command, args, env } => {
            connect_stdio(command, args, env, timeout, notifications).await
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP (Streamable HTTP) transport
// ---------------------------------------------------------------------------

struct HttpTransport {
    http: reqwest::Client,
    url: String,
    /// Base request headers plus the `mcp-session-id` issued during
    /// initialize.  MCP requires the session id on every later request.
    /// The OAuth bearer token is applied on top of these per request.
    headers: reqwest::header::HeaderMap,
    auth: Option<McpAuth>,
    /// Background task reading the standalone notification stream.
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        self.abort_reader();
    }
}

impl HttpTransport {
    /// POST a JSON-RPC message, check the HTTP status, and return the raw
    /// response so callers can inspect headers (e.g. the session id).
    async fn send<T: Serialize>(&self, body: &T) -> Result<reqwest::Response, McpError> {
        let response = self
            .http
            .post(&self.url)
            .headers(auth_headers(&self.headers, self.auth.as_ref()).await)
            .json(body)
            .send()
            .await
            .map_err(|error| McpError::ConnectionFailed(format!("HTTP request failed: {error}")))?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(McpError::OAuth("server requires authentication".into()));
        }
        if !response.status().is_success() {
            return Err(http_status_error(response.status()));
        }
        Ok(response)
    }

    async fn send_and_parse(&self, body: &JsonRpcRequest) -> Result<JsonRpcResponse, McpError> {
        let response = self.send(body).await?;
        crate::wire::parse_http_response(response)
            .await
            .map_err(McpError::ConnectionFailed)
    }

    async fn notify(&self, body: &JsonRpcNotification) -> Result<(), McpError> {
        self.send(body).await.map(|_| ())
    }

    /// Terminate the server session, if one was negotiated (best effort).
    async fn shutdown(&self) {
        self.abort_reader();
        if !self.headers.contains_key(SESSION_ID_HEADER) {
            return;
        }
        let headers = auth_headers(&self.headers, self.auth.as_ref()).await;
        let request = self.http.delete(&self.url).headers(headers).send();
        let _ = tokio::time::timeout(CLEANUP_TIMEOUT, request).await;
    }

    fn abort_reader(&self) {
        if let Some(reader) = self.reader.lock().expect("reader lock poisoned").take() {
            reader.abort();
        }
    }
}

async fn connect_http(
    http: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    timeout: Duration,
    auth: Option<&McpAuth>,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> Result<(Transport, McpClientInfo), McpError> {
    let mut request_headers = build_http_headers(headers);
    request_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    // Streamable HTTP servers may answer with JSON or an SSE stream.
    request_headers.insert(ACCEPT, HeaderValue::from_static("application/json, text/event-stream"));

    let mut transport = HttpTransport {
        http: http.clone(),
        url: url.to_owned(),
        headers: request_headers,
        auth: auth.cloned(),
        reader: Mutex::new(None),
    };

    let info = tokio::time::timeout(timeout, async {
        let response = transport.send(&initialize_request()).await?;
        if let Some(session_id) = response
            .headers()
            .get(SESSION_ID_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
            && let Ok(value) = HeaderValue::from_str(&session_id)
        {
            transport.headers.insert(SESSION_ID_HEADER, value);
        }
        let rpc = crate::wire::parse_http_response(response)
            .await
            .map_err(McpError::ConnectionFailed)?;
        let info = McpClientInfo::from_initialize_result(response_to_result(rpc)?)?;
        transport.notify(&initialized_notification()).await?;
        Ok::<_, McpError>(info)
    })
    .await
    .map_err(|_| McpError::UpstreamTimeout("initialize".into()))??;

    *transport.reader.lock().expect("reader lock poisoned") =
        Some(spawn_http_notification_stream(&transport, notifications));

    Ok((Transport::Http(transport), info))
}

/// Open the standalone notification stream for a Streamable HTTP connection.
///
/// MCP servers push notifications (catalog/resource changes, log messages) on
/// a `GET` SSE stream.  Servers that do not implement it answer 404/405 and
/// the task exits quietly; a closed stream simply stops notifications.
fn spawn_http_notification_stream(
    transport: &HttpTransport,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> JoinHandle<()> {
    let http = transport.http.clone();
    let url = transport.url.clone();
    let headers = transport.headers.clone();
    let auth = transport.auth.clone();

    tokio::spawn(async move {
        let Some(notifications) = notifications else {
            return;
        };
        let request = http
            .get(&url)
            .headers(auth_headers(&headers, auth.as_ref()).await)
            .header(ACCEPT, HeaderValue::from_static("text/event-stream"))
            .send();
        let response = match tokio::time::timeout(NOTIFICATION_STREAM_CONNECT_TIMEOUT, request).await {
            Ok(Ok(response)) if response.status().is_success() => response,
            Ok(Ok(response)) => {
                debug!(
                    status = response.status().as_u16(),
                    "MCP server does not expose a notification stream"
                );
                return;
            }
            Ok(Err(error)) => {
                debug!(%error, "failed to open the MCP notification stream");
                return;
            }
            Err(_) => {
                debug!("timed out opening the MCP notification stream");
                return;
            }
        };
        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("text/event-stream"));
        if !is_sse {
            debug!("MCP notification stream is not text/event-stream");
            return;
        }

        let (event_tx, mut event_rx) = mpsc::channel::<SseEvent>(32);
        tokio::spawn(read_sse_events(response, event_tx));
        while let Some(event) = event_rx.recv().await {
            if event.event_type != "message" {
                continue;
            }
            let message = match serde_json::from_str::<JsonRpcResponse>(&event.data) {
                Ok(message) => message,
                Err(error) => {
                    warn!(%error, "ignoring malformed JSON-RPC message on the MCP notification stream");
                    continue;
                }
            };
            match (message.id, message.method) {
                (None, Some(method)) => {
                    debug!(%method, "forwarding MCP server notification");
                    let _ = notifications.send(ServerNotification {
                        method,
                        params: message.params,
                    });
                }
                (Some(id), Some(_)) => {
                    // Server-initiated request (sampling, elicitation, roots).
                    // P1 does not implement these, so answer method-not-found.
                    let http = http.clone();
                    let url = url.clone();
                    let headers = headers.clone();
                    let auth = auth.clone();
                    tokio::spawn(async move {
                        reject_server_request(&http, &url, &headers, auth.as_ref(), id).await;
                    });
                }
                _ => {
                    // A response on the notification stream: our requests are
                    // answered on their own POST responses, so there is
                    // nothing to correlate here.
                    debug!(id = ?message.id, "ignoring response on the MCP notification stream");
                }
            }
        }
        debug!("MCP notification stream closed");
    })
}

fn http_status_error(status: StatusCode) -> McpError {
    McpError::ConnectionFailed(format!("HTTP {} from MCP server", status.as_u16()))
}

// ---------------------------------------------------------------------------
// SSE transport
// ---------------------------------------------------------------------------

struct SseTransport {
    http: reqwest::Client,
    /// URL that accepts client messages (from the `endpoint` SSE event).
    endpoint: String,
    headers: reqwest::header::HeaderMap,
    auth: Option<McpAuth>,
    pending: PendingResponses,
    reader: Mutex<Option<JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl SseTransport {
    async fn request(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionFailed("SSE stream is closed".into()));
        }

        let (sender, receiver) = oneshot::channel();
        self.pending.lock().expect("pending map poisoned").insert(id, sender);

        let body = JsonRpcRequest {
            jsonrpc: JSONRPC_VERSION,
            id,
            method: method.to_owned(),
            params,
        };
        if let Err(error) = self.post(&body).await {
            self.pending.lock().expect("pending map poisoned").remove(&id);
            return Err(error);
        }

        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(McpError::Rpc {
                code: error.code,
                message: error.message,
                data: error.data,
            }),
            Ok(Err(_)) => Err(McpError::ConnectionFailed("SSE response channel closed".into())),
            Err(_) => {
                self.pending.lock().expect("pending map poisoned").remove(&id);
                self.cancel(id).await;
                Err(McpError::UpstreamTimeout(method.to_owned()))
            }
        }
    }

    async fn post<T: Serialize>(&self, body: &T) -> Result<(), McpError> {
        let response = self
            .http
            .post(&self.endpoint)
            .headers(auth_headers(&self.headers, self.auth.as_ref()).await)
            .json(body)
            .send()
            .await
            .map_err(|error| McpError::ConnectionFailed(format!("SSE POST failed: {error}")))?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(McpError::OAuth("server requires authentication".into()));
        }
        if !response.status().is_success() {
            return Err(http_status_error(response.status()));
        }
        Ok(())
    }

    /// Tell the server we gave up on a request (best effort).
    async fn cancel(&self, request_id: u64) {
        let body = JsonRpcNotification {
            jsonrpc: JSONRPC_VERSION,
            method: "notifications/cancelled".into(),
            params: Some(serde_json::json!({ "requestId": request_id, "reason": "timeout" })),
        };
        let _ = tokio::time::timeout(CLEANUP_TIMEOUT, self.post(&body)).await;
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        fail_pending(&self.pending, "MCP client closed");
        if let Some(reader) = self.reader.lock().expect("reader lock poisoned").take() {
            reader.abort();
        }
    }
}

async fn connect_sse(
    http: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    timeout: Duration,
    auth: Option<&McpAuth>,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> Result<(Transport, McpClientInfo), McpError> {
    let mut request_headers = build_http_headers(headers);
    request_headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

    let connection = tokio::time::timeout(timeout, async {
        let response = http
            .get(url)
            .headers(auth_headers(&request_headers, auth).await)
            .send()
            .await
            .map_err(|error| McpError::ConnectionFailed(format!("SSE connection failed: {error}")))?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(McpError::OAuth("server requires authentication".into()));
        }
        if !response.status().is_success() {
            return Err(http_status_error(response.status()));
        }

        let (event_tx, mut event_rx) = mpsc::channel::<SseEvent>(32);
        tokio::spawn(read_sse_events(response, event_tx));
        let endpoint = wait_for_endpoint(&mut event_rx, url)
            .await
            .map_err(McpError::ConnectionFailed)?;

        // Client messages travel over plain POSTs once the endpoint is known.
        request_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let reader = spawn_sse_dispatcher(
            event_rx,
            Arc::clone(&pending),
            Arc::clone(&closed),
            http.clone(),
            endpoint.clone(),
            request_headers.clone(),
            auth.cloned(),
            notifications.clone(),
        );
        let transport = SseTransport {
            http: http.clone(),
            endpoint,
            headers: request_headers,
            auth: auth.cloned(),
            pending,
            reader: Mutex::new(Some(reader)),
            closed,
        };

        let result = transport
            .request(1, "initialize", Some(initialize_params()), timeout)
            .await?;
        let info = McpClientInfo::from_initialize_result(result)?;
        transport.post(&initialized_notification()).await?;
        Ok::<_, McpError>((Transport::Sse(transport), info))
    })
    .await
    .map_err(|_| McpError::UpstreamTimeout("initialize".into()))??;

    Ok(connection)
}

/// Dispatch JSON-RPC messages from the SSE stream until it closes.
///
/// Responses are routed to the waiting request by id; notifications are
/// ignored (P1); server-initiated requests are answered with `-32601`.
#[allow(clippy::too_many_arguments)]
fn spawn_sse_dispatcher(
    mut event_rx: mpsc::Receiver<SseEvent>,
    pending: PendingResponses,
    closed: Arc<AtomicBool>,
    http: reqwest::Client,
    endpoint: String,
    headers: reqwest::header::HeaderMap,
    auth: Option<McpAuth>,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if event.event_type != "message" {
                continue;
            }
            let message = match serde_json::from_str::<JsonRpcResponse>(&event.data) {
                Ok(message) => message,
                Err(error) => {
                    warn!(%error, "ignoring malformed JSON-RPC message on MCP SSE stream");
                    continue;
                }
            };
            let Some(id) = message.id else {
                // Server notification: forward to the host, which relays it to
                // the renderer.  Dropped when nobody subscribed.
                if let (Some(method), Some(notifications)) = (message.method, notifications.as_ref()) {
                    debug!(%method, "forwarding MCP server notification");
                    let _ = notifications.send(ServerNotification {
                        method,
                        params: message.params,
                    });
                }
                continue;
            };
            if message.method.is_some() {
                // Server-initiated request (sampling, elicitation, roots).
                // P1 does not implement these, so answer method-not-found.
                let http = http.clone();
                let endpoint = endpoint.clone();
                let headers = headers.clone();
                let auth = auth.clone();
                tokio::spawn(async move { reject_server_request(&http, &endpoint, &headers, auth.as_ref(), id).await });
                continue;
            }
            let sender = pending.lock().expect("pending map poisoned").remove(&id);
            if let Some(sender) = sender {
                let outcome = match message.error {
                    Some(error) => Err(error),
                    None => Ok(message.result.unwrap_or(Value::Null)),
                };
                let _ = sender.send(outcome);
            }
        }

        // The stream ended: fail every in-flight request immediately instead
        // of letting each one hit its own timeout.
        closed.store(true, Ordering::SeqCst);
        fail_pending(&pending, "SSE stream closed");
    })
}

async fn reject_server_request(
    http: &reqwest::Client,
    endpoint: &str,
    headers: &reqwest::header::HeaderMap,
    auth: Option<&McpAuth>,
    id: u64,
) {
    let body = serde_json::json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": -32601,
            "message": "Method not found: server-initiated requests are not supported by the AionUi MCP Apps host",
        },
    });
    let request = http
        .post(endpoint)
        .headers(auth_headers(headers, auth).await)
        .json(&body)
        .send();
    let _ = tokio::time::timeout(CLEANUP_TIMEOUT, request).await;
}

fn fail_pending(pending: &PendingResponses, reason: &str) {
    let requests = std::mem::take(&mut *pending.lock().expect("pending map poisoned"));
    for (_, sender) in requests {
        let _ = sender.send(Err(JsonRpcError {
            code: -32000,
            message: reason.to_owned(),
            data: None,
        }));
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC helpers
// ---------------------------------------------------------------------------

fn initialize_params() -> Value {
    serde_json::json!({
        "protocolVersion": CLIENT_PROTOCOL_VERSION,
        "capabilities": {
            // MCP Apps UI extension, declared under both the legacy
            // `experimental` slot and the modern `extensions` slot.
            "extensions": { MCP_APPS_UI_EXTENSION: {} },
            "experimental": { MCP_APPS_UI_EXTENSION: {} }
        },
        "clientInfo": {
            "name": CLIENT_NAME,
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn initialize_request() -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION,
        id: 1,
        method: "initialize".into(),
        params: Some(initialize_params()),
    }
}

fn initialized_notification() -> JsonRpcNotification {
    JsonRpcNotification {
        jsonrpc: JSONRPC_VERSION,
        method: "notifications/initialized".into(),
        params: None,
    }
}

/// Map a JSON-RPC response onto its result value.
fn response_to_result(response: JsonRpcResponse) -> Result<Value, McpError> {
    match (response.result, response.error) {
        (_, Some(error)) => Err(McpError::Rpc {
            code: error.code,
            message: error.message,
            data: error.data,
        }),
        (Some(result), None) => Ok(result),
        (None, None) => Err(McpError::ConnectionFailed(
            "JSON-RPC response has neither result nor error".into(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // -- McpClientInfo -----------------------------------------------------

    #[test]
    fn client_info_parses_initialize_result() {
        let info = McpClientInfo::from_initialize_result(json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "demo", "version": "1.0.0" }
        }))
        .unwrap();

        assert_eq!(info.protocol_version, "2025-06-18");
        assert_eq!(info.capabilities["tools"], json!({}));
        assert_eq!(info.server_info.unwrap()["name"], "demo");
    }

    #[test]
    fn client_info_defaults_missing_capabilities() {
        let info = McpClientInfo::from_initialize_result(json!({ "protocolVersion": "2025-06-18" })).unwrap();
        assert_eq!(info.capabilities, json!({}));
        assert!(info.server_info.is_none());
    }

    #[test]
    fn client_info_requires_protocol_version() {
        let error = McpClientInfo::from_initialize_result(json!({ "capabilities": {} })).unwrap_err();
        assert!(matches!(error, McpError::ConnectionFailed(_)));
        assert!(error.to_string().contains("protocolVersion"));
    }

    #[test]
    fn client_info_detects_modern_ui_extension() {
        let info = McpClientInfo::from_initialize_result(json!({
            "protocolVersion": "2026-07-28",
            "capabilities": { "extensions": { "io.modelcontextprotocol/ui": {} } }
        }))
        .unwrap();
        assert!(info.supports_ui_extension());
    }

    #[test]
    fn client_info_detects_legacy_ui_extension() {
        let info = McpClientInfo::from_initialize_result(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "experimental": { "io.modelcontextprotocol/ui": {} } }
        }))
        .unwrap();
        assert!(info.supports_ui_extension());
    }

    #[test]
    fn client_info_without_ui_extension() {
        let info = McpClientInfo::from_initialize_result(json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} }
        }))
        .unwrap();
        assert!(!info.supports_ui_extension());
    }

    // -- Request builders --------------------------------------------------

    #[test]
    fn initialize_request_declares_ui_extension() {
        let request = initialize_request();
        assert_eq!(request.id, 1);
        assert_eq!(request.method, "initialize");
        let params = request.params.unwrap();
        assert_eq!(params["protocolVersion"], CLIENT_PROTOCOL_VERSION);
        assert_eq!(params["clientInfo"]["name"], CLIENT_NAME);
        assert_eq!(
            params["capabilities"]["experimental"][MCP_APPS_UI_EXTENSION],
            json!({}),
            "legacy handshake must see the UI extension under experimental"
        );
        assert_eq!(
            params["capabilities"]["extensions"][MCP_APPS_UI_EXTENSION],
            json!({}),
            "modern handshake must see the UI extension under extensions"
        );
    }

    #[test]
    fn initialized_notification_shape() {
        let notification = initialized_notification();
        assert_eq!(notification.method, "notifications/initialized");
        assert!(notification.params.is_none());
    }

    // -- Response mapping --------------------------------------------------

    #[test]
    fn response_to_result_returns_value() {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: Some(2),
            method: None,
            params: None,
            result: Some(json!({ "tools": [] })),
            error: None,
        };
        assert_eq!(response_to_result(response).unwrap(), json!({ "tools": [] }));
    }

    #[test]
    fn response_to_result_maps_rpc_error() {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: Some(2),
            method: None,
            params: None,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: "method not found".into(),
                data: Some(json!({ "method": "tools/nope" })),
            }),
        };
        match response_to_result(response).unwrap_err() {
            McpError::Rpc { code, message, data } => {
                assert_eq!(code, -32601);
                assert_eq!(message, "method not found");
                assert_eq!(data.unwrap()["method"], "tools/nope");
            }
            other => panic!("expected McpError::Rpc, got {other:?}"),
        }
    }

    #[test]
    fn response_to_result_rejects_empty_response() {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: Some(2),
            method: None,
            params: None,
            result: None,
            error: None,
        };
        assert!(matches!(
            response_to_result(response),
            Err(McpError::ConnectionFailed(_))
        ));
    }

    // -- Lifecycle ---------------------------------------------------------

    #[tokio::test]
    async fn connect_unreachable_http_fails() {
        let transport = McpServerTransport::Http {
            url: "http://127.0.0.1:1/mcp-unreachable".into(),
            headers: HashMap::new(),
        };
        // Windows may take a couple of seconds to refuse the connection.
        let error = McpClient::connect_with_timeout(reqwest::Client::new(), &transport, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert!(matches!(error, McpError::ConnectionFailed(_)), "got {error:?}");
    }
}
