//! Integration tests for the long-lived MCP Apps client.
//!
//! Exercises the HTTP (Streamable HTTP) and SSE transports against in-process
//! mock MCP servers: handshake, tool catalog, RPC error mapping, request-id
//! correlation, timeouts with cancellation, stream closure, and the
//! method-not-found answer to server-initiated requests.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use aionui_mcp::{McpClient, McpError, McpServerTransport};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use futures_util::stream::unfold;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------
// HTTP (Streamable HTTP) mock server
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct HttpMockState {
    received: Arc<Mutex<Vec<RecordedRequest>>>,
}

struct RecordedRequest {
    method: String,
    session_id: Option<String>,
}

async fn spawn_http_mock() -> (String, HttpMockState, JoinHandle<()>) {
    let state = HttpMockState::default();
    let app = Router::new()
        .route("/mcp", post(http_mock_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/mcp"), state, handle)
}

async fn http_mock_handler(State(state): State<HttpMockState>, headers: HeaderMap, body: String) -> Response {
    let Ok(request) = serde_json::from_str::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    let session_id = headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    state.received.lock().await.push(RecordedRequest {
        method: method.clone(),
        session_id,
    });

    let Some(id) = request.get("id").cloned() else {
        // Notification: acknowledge without a body, as Streamable HTTP requires.
        return StatusCode::ACCEPTED.into_response();
    };

    match method.as_str() {
        "initialize" => (
            StatusCode::OK,
            [("content-type", "application/json"), ("mcp-session-id", "session-123")],
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "experimental": { "io.modelcontextprotocol/ui": {} }
                    },
                    "serverInfo": { "name": "mock-http", "version": "0.1.0" }
                }
            })
            .to_string(),
        )
            .into_response(),
        "tools/list" => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [{
                    "name": "render_demo",
                    "description": "Render the demo app",
                    "inputSchema": { "type": "object" },
                    "_meta": {
                        "ui": { "resourceUri": "ui://demo/app.html" },
                        "ui/resourceUri": "ui://demo/app.html"
                    }
                }]
            }
        }))
        .into_response(),
        "explode" => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "invalid params",
                "data": { "field": "arguments" }
            }
        }))
        .into_response(),
        other => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unknown method {other}") }
        }))
        .into_response(),
    }
}

fn http_transport(url: &str) -> McpServerTransport {
    McpServerTransport::Http {
        url: url.to_owned(),
        headers: HashMap::new(),
    }
}

// ---------------------------------------------------------------------------
// SSE mock server
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct SseMockState {
    /// Sender into the open SSE stream, if any client is connected.
    events: Arc<Mutex<Option<mpsc::UnboundedSender<Event>>>>,
    /// Every message POSTed by the client, for assertions.
    received: Arc<Mutex<Vec<Value>>>,
}

async fn spawn_sse_mock() -> (String, SseMockState, JoinHandle<()>) {
    let state = SseMockState::default();
    let app = Router::new()
        .route("/sse", get(sse_mock_get))
        .route("/messages", post(sse_mock_post))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/sse"), state, handle)
}

async fn sse_mock_get(State(state): State<SseMockState>) -> Response {
    let (tx, rx) = mpsc::unbounded_channel::<Event>();
    *state.events.lock().await = Some(tx.clone());
    let _ = tx.send(Event::default().event("endpoint").data("/messages"));

    let stream = unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (Ok::<Event, Infallible>(event), rx))
    });
    Sse::new(stream).into_response()
}

fn send_sse_event(tx: &mpsc::UnboundedSender<Event>, payload: Value) {
    let _ = tx.send(Event::default().event("message").data(payload.to_string()));
}

async fn sse_mock_post(State(state): State<SseMockState>, body: String) -> StatusCode {
    let Ok(request) = serde_json::from_str::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    state.received.lock().await.push(request.clone());

    let method = request["method"].as_str().unwrap_or_default().to_owned();

    match method.as_str() {
        // Simulate a server that goes away: drop the only stream sender.
        "shutdown" => {
            *state.events.lock().await = None;
            return StatusCode::ACCEPTED;
        }
        // Simulate a server that never answers.
        "hang" => return StatusCode::ACCEPTED,
        _ => {}
    }

    let Some(id) = request.get("id").cloned() else {
        return StatusCode::ACCEPTED; // notification
    };

    let Some(tx) = state.events.lock().await.clone() else {
        return StatusCode::ACCEPTED;
    };

    match method.as_str() {
        "initialize" => send_sse_event(
            &tx,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "experimental": { "io.modelcontextprotocol/ui": {} }
                    },
                    "serverInfo": { "name": "mock-sse", "version": "0.1.0" }
                }
            }),
        ),
        "tools/list" => send_sse_event(
            &tx,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "render_demo",
                        "_meta": { "ui": { "resourceUri": "ui://demo/app.html" } }
                    }]
                }
            }),
        ),
        "slow" => {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                send_sse_event(
                    &tx,
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "delayed": true } }),
                );
            });
        }
        "fast" => send_sse_event(
            &tx,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "delayed": false } }),
        ),
        "server_request" => {
            // Ask the client something it does not implement, then answer the
            // original request so the test can proceed.
            send_sse_event(
                &tx,
                json!({
                    "jsonrpc": "2.0",
                    "id": 9_999,
                    "method": "sampling/createMessage",
                    "params": {}
                }),
            );
            send_sse_event(
                &tx,
                json!({ "jsonrpc": "2.0", "id": id, "result": { "notified": true } }),
            );
        }
        "explode" => send_sse_event(
            &tx,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": "invalid params", "data": { "field": "arguments" } }
            }),
        ),
        other => send_sse_event(
            &tx,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("unknown method {other}") }
            }),
        ),
    }

    StatusCode::ACCEPTED
}

fn sse_transport(url: &str) -> McpServerTransport {
    McpServerTransport::Sse {
        url: url.to_owned(),
        headers: HashMap::new(),
    }
}

// ---------------------------------------------------------------------------
// HTTP transport
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_connect_completes_handshake() {
    let (url, state, server) = spawn_http_mock().await;

    let client = McpClient::connect(reqwest::Client::new(), &http_transport(&url))
        .await
        .expect("HTTP handshake should succeed");

    assert_eq!(client.protocol_version(), "2025-06-18");
    assert_eq!(client.server_info().unwrap()["name"], "mock-http");
    assert!(client.info().supports_ui_extension());
    assert!(client.is_connected());

    let received = state.received.lock().await;
    let methods: Vec<&str> = received.iter().map(|request| request.method.as_str()).collect();
    assert_eq!(methods, ["initialize", "notifications/initialized"]);
    assert_eq!(
        received[1].session_id.as_deref(),
        Some("session-123"),
        "the initialized notification must echo the negotiated session id"
    );
    drop(received);

    client.close().await;
    server.abort();
}

#[tokio::test]
async fn http_tools_list_preserves_meta() {
    let (url, state, server) = spawn_http_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &http_transport(&url))
        .await
        .unwrap();

    let result = client.request("tools/list", None).await.unwrap();

    assert_eq!(result["tools"][0]["name"], "render_demo");
    assert_eq!(result["tools"][0]["_meta"]["ui"]["resourceUri"], "ui://demo/app.html");
    assert_eq!(
        result["tools"][0]["_meta"]["ui/resourceUri"], "ui://demo/app.html",
        "legacy _meta key must survive verbatim"
    );

    let received = state.received.lock().await;
    assert_eq!(
        received.last().unwrap().session_id.as_deref(),
        Some("session-123"),
        "every request after initialize must carry the session id"
    );

    server.abort();
}

#[tokio::test]
async fn http_rpc_error_maps_to_mcp_error() {
    let (url, _state, server) = spawn_http_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &http_transport(&url))
        .await
        .unwrap();

    let error = client.request("explode", None).await.unwrap_err();

    match error {
        McpError::Rpc { code, message, data } => {
            assert_eq!(code, -32602);
            assert_eq!(message, "invalid params");
            assert_eq!(data.unwrap()["field"], "arguments");
        }
        other => panic!("expected McpError::Rpc, got {other:?}"),
    }

    server.abort();
}

#[tokio::test]
async fn http_unauthorized_maps_to_oauth_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = Router::new().route(
            "/mcp",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    [(axum::http::header::WWW_AUTHENTICATE, "Bearer realm=\"mcp\"")],
                )
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });

    let transport = http_transport(&format!("http://{addr}/mcp"));
    let error = McpClient::connect(reqwest::Client::new(), &transport)
        .await
        .unwrap_err();

    assert!(matches!(error, McpError::OAuth(_)), "got {error:?}");
    server.abort();
}

#[tokio::test]
async fn connect_stdio_reports_spawn_failure() {
    let transport = McpServerTransport::Stdio {
        command: "definitely-not-a-real-binary-aionui".into(),
        args: vec![],
        env: HashMap::new(),
    };
    let error = McpClient::connect(reqwest::Client::new(), &transport)
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::ConnectionFailed(_)), "got {error:?}");
    assert!(error.to_string().contains("failed to start"), "{error}");
}

// ---------------------------------------------------------------------------
// SSE transport
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sse_connect_completes_handshake() {
    let (url, state, server) = spawn_sse_mock().await;

    let client = McpClient::connect(reqwest::Client::new(), &sse_transport(&url))
        .await
        .expect("SSE handshake should succeed");

    assert_eq!(client.protocol_version(), "2025-11-25");
    assert_eq!(client.server_info().unwrap()["name"], "mock-sse");
    assert!(client.is_connected());

    let received = state.received.lock().await;
    let methods: Vec<&str> = received
        .iter()
        .map(|request| request["method"].as_str().unwrap())
        .collect();
    assert_eq!(methods, ["initialize", "notifications/initialized"]);
    drop(received);

    client.close().await;
    assert!(!client.is_connected());
    server.abort();
}

#[tokio::test]
async fn sse_tools_list_roundtrip() {
    let (url, _state, server) = spawn_sse_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &sse_transport(&url))
        .await
        .unwrap();

    let result = client.request("tools/list", None).await.unwrap();
    assert_eq!(result["tools"][0]["_meta"]["ui"]["resourceUri"], "ui://demo/app.html");

    server.abort();
}

#[tokio::test]
async fn sse_rpc_error_maps_to_mcp_error() {
    let (url, _state, server) = spawn_sse_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &sse_transport(&url))
        .await
        .unwrap();

    let error = client.request("explode", None).await.unwrap_err();
    match error {
        McpError::Rpc { code, message, data } => {
            assert_eq!(code, -32602);
            assert_eq!(message, "invalid params");
            assert_eq!(data.unwrap()["field"], "arguments");
        }
        other => panic!("expected McpError::Rpc, got {other:?}"),
    }

    server.abort();
}

#[tokio::test]
async fn sse_concurrent_requests_correlate_by_id() {
    let (url, _state, server) = spawn_sse_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &sse_transport(&url))
        .await
        .unwrap();

    // The mock answers "slow" after 100ms and "fast" immediately, so
    // responses arrive out of request order.
    let (slow, fast) = tokio::join!(client.request("slow", None), client.request("fast", None));

    assert_eq!(slow.unwrap()["delayed"], true);
    assert_eq!(fast.unwrap()["delayed"], false);

    server.abort();
}

#[tokio::test]
async fn sse_timeout_cancels_upstream_request() {
    let (url, state, server) = spawn_sse_mock().await;
    let client =
        McpClient::connect_with_timeout(reqwest::Client::new(), &sse_transport(&url), Duration::from_millis(300))
            .await
            .unwrap();

    let error = client.request("hang", None).await.unwrap_err();
    assert!(matches!(error, McpError::UpstreamTimeout(_)), "got {error:?}");

    // A timed-out request must be cancelled upstream.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let cancelled = state
            .received
            .lock()
            .await
            .iter()
            .find(|message| message["method"] == "notifications/cancelled")
            .cloned();
        if let Some(notification) = cancelled {
            assert!(
                notification["params"]["requestId"].is_number(),
                "cancelled notification must name the abandoned request: {notification}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for notifications/cancelled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    server.abort();
}

#[tokio::test]
async fn sse_stream_close_fails_pending_requests() {
    let (url, _state, server) = spawn_sse_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &sse_transport(&url))
        .await
        .unwrap();

    client.notify("shutdown", None).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while client.is_connected() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "client never noticed the closed SSE stream"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let error = client.request("tools/list", None).await.unwrap_err();
    assert!(matches!(error, McpError::ConnectionFailed(_)), "got {error:?}");

    server.abort();
}

#[tokio::test]
async fn sse_server_initiated_request_gets_method_not_found() {
    let (url, state, server) = spawn_sse_mock().await;
    let client = McpClient::connect(reqwest::Client::new(), &sse_transport(&url))
        .await
        .unwrap();

    // The mock emits sampling/createMessage (id 9999) before answering.
    client.request("server_request", None).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let response = state
            .received
            .lock()
            .await
            .iter()
            .find(|message| message["id"] == 9_999)
            .cloned();
        if let Some(response) = response {
            assert_eq!(response["error"]["code"], -32601);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the -32601 response to the server request"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    server.abort();
}
