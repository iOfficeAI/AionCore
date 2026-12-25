//! stdio transport for the MCP Apps client.
//!
//! MCP stdio framing is newline-delimited JSON (no `Content-Length`
//! headers).  Each connection owns one child process; the apps host recycles
//! idle connections, which kills the child.
//!
//! Note: this spawns a dedicated process instance per (user, server).  The
//! ACP agent keeps its own stdio connection for model tool execution, so a
//! stateful server sees two processes — a Core-owned shared proxy is future
//! work.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::{
    JSONRPC_VERSION, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, McpClientInfo, PendingResponses,
    ServerNotification, Transport, fail_pending, initialize_params, initialized_notification,
};
use crate::error::McpError;

/// One child process plus the JSON-RPC routing state.
pub(super) struct StdioTransport {
    child: Mutex<Option<Child>>,
    /// Child stdin; shared with the reader so it can reject server requests.
    writer: Arc<AsyncMutex<Option<ChildStdin>>>,
    pending: PendingResponses,
    reader: Mutex<Option<JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock()
            && let Some(child) = child.as_mut()
        {
            let _ = child.start_kill();
        }
        if let Ok(mut reader) = self.reader.lock()
            && let Some(reader) = reader.take()
        {
            reader.abort();
        }
    }
}

impl StdioTransport {
    pub(super) fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub(super) async fn request(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionFailed("MCP stdio process has exited".into()));
        }

        let (sender, receiver) = oneshot::channel();
        self.pending.lock().expect("pending map poisoned").insert(id, sender);

        let body = JsonRpcRequest {
            jsonrpc: JSONRPC_VERSION,
            id,
            method: method.to_owned(),
            params,
        };
        if let Err(error) = self.write(&body).await {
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
            Ok(Err(_)) => Err(McpError::ConnectionFailed("MCP stdio response channel closed".into())),
            Err(_) => {
                self.pending.lock().expect("pending map poisoned").remove(&id);
                Err(McpError::UpstreamTimeout(method.to_owned()))
            }
        }
    }

    pub(super) async fn notify(&self, body: &JsonRpcNotification) -> Result<(), McpError> {
        self.write(body).await
    }

    async fn write<T: Serialize>(&self, body: &T) -> Result<(), McpError> {
        let mut line = serde_json::to_string(body).map_err(McpError::Json)?;
        line.push('\n');

        let mut guard = self.writer.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::ConnectionFailed("MCP stdio process is not running".into()));
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| McpError::ConnectionFailed(format!("MCP stdio write failed: {error}")))?;
        stdin
            .flush()
            .await
            .map_err(|error| McpError::ConnectionFailed(format!("MCP stdio flush failed: {error}")))
    }

    pub(super) async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Dropping stdin signals EOF to well-behaved servers.
        self.writer.lock().await.take();
        // Take the child out of the lock before awaiting `kill`.
        let child = self.child.lock().expect("child lock poisoned").take();
        if let Some(mut child) = child {
            let _ = child.kill().await;
        }
        if let Some(reader) = self.reader.lock().expect("reader lock poisoned").take() {
            reader.abort();
        }
    }
}

/// Spawn the child process and complete the `initialize` handshake.
pub(super) async fn connect_stdio(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    timeout: Duration,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> Result<(Transport, McpClientInfo), McpError> {
    let mut child_command = Command::new(command);
    child_command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if !env.is_empty() {
        child_command.envs(env);
    }
    let mut child = child_command
        .spawn()
        .map_err(|error| McpError::ConnectionFailed(format!("failed to start '{command}': {error}")))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| McpError::ConnectionFailed("MCP stdio process has no stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| McpError::ConnectionFailed("MCP stdio process has no stdout".into()))?;

    let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let writer = Arc::new(AsyncMutex::new(Some(stdin)));
    let reader = spawn_reader(
        stdout,
        Arc::clone(&writer),
        Arc::clone(&pending),
        Arc::clone(&closed),
        notifications,
    );
    let transport = StdioTransport {
        child: Mutex::new(Some(child)),
        writer,
        pending,
        reader: Mutex::new(Some(reader)),
        closed,
    };

    let info = tokio::time::timeout(timeout, async {
        let result = transport
            .request(1, "initialize", Some(initialize_params()), timeout)
            .await?;
        let info = McpClientInfo::from_initialize_result(result)?;
        transport.notify(&initialized_notification()).await?;
        Ok::<_, McpError>(info)
    })
    .await
    .map_err(|_| McpError::UpstreamTimeout("initialize".into()))??;

    Ok((Transport::Stdio(transport), info))
}

/// Read newline-delimited JSON-RPC messages from the child until it exits.
fn spawn_reader(
    stdout: ChildStdout,
    writer: Arc<AsyncMutex<Option<ChildStdin>>>,
    pending: PendingResponses,
    closed: Arc<AtomicBool>,
    notifications: Option<broadcast::Sender<ServerNotification>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    warn!(%error, "MCP stdio read failed");
                    break;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let message = match serde_json::from_str::<JsonRpcResponse>(&line) {
                Ok(message) => message,
                Err(error) => {
                    warn!(%error, "ignoring malformed JSON-RPC line on MCP stdio");
                    continue;
                }
            };
            route_stdio_message(message, &writer, &pending, notifications.as_ref()).await;
        }

        // The process exited: fail every in-flight request immediately
        // instead of letting each one hit its own timeout.
        closed.store(true, Ordering::SeqCst);
        fail_pending(&pending, "MCP stdio process exited");
    })
}

/// Route one framed JSON-RPC message from the child.
async fn route_stdio_message(
    message: JsonRpcResponse,
    writer: &Arc<AsyncMutex<Option<ChildStdin>>>,
    pending: &PendingResponses,
    notifications: Option<&broadcast::Sender<ServerNotification>>,
) {
    match (message.id, message.method) {
        (None, Some(method)) => {
            if let Some(notifications) = notifications {
                debug!(%method, "forwarding MCP server notification");
                let _ = notifications.send(ServerNotification {
                    method,
                    params: message.params,
                });
            }
        }
        (Some(id), Some(_)) => {
            // Server-initiated request (sampling, elicitation, roots). P1
            // does not implement these, so answer method-not-found.
            let body = serde_json::json!({
                "jsonrpc": JSONRPC_VERSION,
                "id": id,
                "error": {
                    "code": -32601,
                    "message": "Method not found: server-initiated requests are not supported by the AionUi MCP Apps host",
                },
            });
            let mut line = body.to_string();
            line.push('\n');
            let mut guard = writer.lock().await;
            if let Some(stdin) = guard.as_mut() {
                let _ = stdin.write_all(line.as_bytes()).await;
                let _ = stdin.flush().await;
            }
        }
        (Some(id), None) => {
            if let Some(sender) = pending.lock().expect("pending map poisoned").remove(&id) {
                let outcome = match message.error {
                    Some(error) => Err(error),
                    None => Ok(message.result.unwrap_or(Value::Null)),
                };
                let _ = sender.send(outcome);
            }
        }
        (None, None) => {}
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::JsonRpcError;
    use serde_json::json;

    fn response(id: Option<u64>, method: Option<&str>, result: Option<Value>) -> JsonRpcResponse {
        JsonRpcResponse {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            method: method.map(str::to_owned),
            params: None,
            result,
            error: None,
        }
    }

    #[tokio::test]
    async fn routes_responses_to_pending_requests() {
        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let (sender, receiver) = oneshot::channel();
        pending.lock().unwrap().insert(7, sender);
        let writer = Arc::new(AsyncMutex::new(None));

        route_stdio_message(
            response(Some(7), None, Some(json!({ "ok": true }))),
            &writer,
            &pending,
            None,
        )
        .await;

        assert_eq!(receiver.await.unwrap().unwrap(), json!({ "ok": true }));
        assert!(pending.lock().unwrap().is_empty(), "the pending entry is consumed");
    }

    #[tokio::test]
    async fn routes_error_responses_to_pending_requests() {
        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let (sender, receiver) = oneshot::channel();
        pending.lock().unwrap().insert(9, sender);
        let writer = Arc::new(AsyncMutex::new(None));

        let mut message = response(Some(9), None, None);
        message.error = Some(JsonRpcError {
            code: -32602,
            message: "bad params".into(),
            data: None,
        });
        route_stdio_message(message, &writer, &pending, None).await;

        let error = receiver.await.unwrap().unwrap_err();
        assert_eq!(error.code, -32602);
    }

    #[tokio::test]
    async fn forwards_server_notifications() {
        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let writer = Arc::new(AsyncMutex::new(None));
        let (notifications, mut receiver) = broadcast::channel(4);

        let mut message = response(None, Some("notifications/tools/list_changed"), None);
        message.params = Some(json!({ "reason": "test" }));
        route_stdio_message(message, &writer, &pending, Some(&notifications)).await;

        let notification = receiver.recv().await.unwrap();
        assert_eq!(notification.method, "notifications/tools/list_changed");
        assert_eq!(notification.params.unwrap()["reason"], "test");
    }

    #[tokio::test]
    async fn server_requests_are_rejected_without_a_writer() {
        // No stdin available (process shutting down): the rejection is a
        // no-op and must not panic or touch the pending map.
        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let writer = Arc::new(AsyncMutex::new(None));

        route_stdio_message(
            response(Some(11), Some("sampling/createMessage"), None),
            &writer,
            &pending,
            None,
        )
        .await;

        assert!(pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connect_reports_spawn_failure() {
        let transport = super::super::McpServerTransport::Stdio {
            command: "definitely-not-a-real-binary-aionui".into(),
            args: vec![],
            env: HashMap::new(),
        };
        let error =
            super::super::McpClient::connect_with_timeout(reqwest::Client::new(), &transport, Duration::from_secs(5))
                .await
                .unwrap_err();
        assert!(matches!(error, McpError::ConnectionFailed(_)), "got {error:?}");
        assert!(error.to_string().contains("failed to start"), "{error}");
    }
}
