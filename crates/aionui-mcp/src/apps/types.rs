//! Domain types for the MCP Apps host.
//!
//! Normalizes the two `_meta` generations advertised by MCP servers, tracks
//! live view sessions, and enforces per-view rate/concurrency limits.  No I/O.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::error::McpError;

// ---------------------------------------------------------------------------
// _meta.ui normalization
// ---------------------------------------------------------------------------

/// A `ui://` resource URI plus the metadata the host needs to embed it.
#[derive(Debug, Clone, PartialEq)]
pub struct UiMeta {
    pub resource_uri: String,
    /// Host allowlist for `ui/open-link`.
    pub domain: Option<String>,
    pub prefers_border: Option<bool>,
    pub csp: Option<Value>,
    pub permissions: Option<Value>,
    /// The complete `_meta` object, preserved verbatim for the view.
    pub raw: Value,
}

/// Normalize both `_meta` generations into [`UiMeta`].
///
/// Precedence (new first, legacy fills the gaps):
///
/// 1. `_meta.ui.resourceUri` (modern)
/// 2. `_meta["ui/resourceUri"]` (legacy)
/// 3. `_meta["ui.resourceUri"]` (defensive)
///
/// Legacy servers may also advertise `ui/domain` and `ui/prefersBorder` next
/// to the URI; those fill fields the modern object does not set.
pub fn normalize_ui_meta(meta: Option<&Value>) -> Option<UiMeta> {
    let meta = meta?;
    let modern = meta.get("ui").and_then(Value::as_object);

    let resource_uri = modern
        .and_then(|ui| ui.get("resourceUri"))
        .and_then(Value::as_str)
        .or_else(|| legacy_field(meta, "ui/resourceUri").and_then(Value::as_str))
        .or_else(|| legacy_field(meta, "ui.resourceUri").and_then(Value::as_str))?
        .to_owned();

    Some(UiMeta {
        resource_uri,
        domain: modern
            .and_then(|ui| ui.get("domain"))
            .and_then(Value::as_str)
            .or_else(|| legacy_field(meta, "ui/domain").and_then(Value::as_str))
            .map(str::to_owned),
        prefers_border: modern
            .and_then(|ui| ui.get("prefersBorder"))
            .and_then(Value::as_bool)
            .or_else(|| legacy_field(meta, "ui/prefersBorder").and_then(Value::as_bool)),
        csp: modern.and_then(|ui| ui.get("csp")).cloned(),
        permissions: modern.and_then(|ui| ui.get("permissions")).cloned(),
        raw: meta.clone(),
    })
}

fn legacy_field<'a>(meta: &'a Value, key: &str) -> Option<&'a Value> {
    meta.get(key)
}

// ---------------------------------------------------------------------------
// View sessions
// ---------------------------------------------------------------------------

/// A live view bound to exactly one MCP app.
///
/// The view id and token are independent: the id is public (used as a key),
/// the token authenticates every view RPC and binds it to the user that
/// opened the view.
#[derive(Debug, Clone)]
pub struct ViewSession {
    pub view_id: String,
    pub token: String,
    pub user_id: String,
    pub conversation_id: Option<String>,
    pub server_id: String,
    pub server_name: String,
    pub tool_name: String,
    pub resource_uri: String,
    pub mime_type: String,
    /// Host allowlist for `ui/open-link` from the tool's `_meta.ui.domain`.
    pub domain: Option<String>,
    pub created_at: Instant,
    pub last_active: Instant,
    /// Per-view rate and concurrency limiter.
    pub rpc_limiter: Arc<ViewRpcLimiter>,
}

// ---------------------------------------------------------------------------
// Per-view limiter
// ---------------------------------------------------------------------------

/// Maximum concurrent RPCs per view.
pub const MAX_VIEW_CONCURRENT_RPCS: usize = 4;

/// Maximum view RPCs per minute per view.
pub const MAX_VIEW_RPC_PER_MINUTE: u32 = 20;

const RPC_WINDOW: Duration = Duration::from_secs(60);

/// Per-view rate and concurrency limiter.
///
/// A fixed one-minute window bounds the request rate; a semaphore bounds the
/// number of in-flight requests.  Both are per view, so one runaway iframe
/// cannot starve the others.
#[derive(Debug)]
pub struct ViewRpcLimiter {
    concurrent: Semaphore,
    window: Mutex<RateWindow>,
}

#[derive(Debug)]
struct RateWindow {
    start: Instant,
    count: u32,
}

impl ViewRpcLimiter {
    pub fn new() -> Self {
        Self {
            concurrent: Semaphore::new(MAX_VIEW_CONCURRENT_RPCS),
            window: Mutex::new(RateWindow {
                start: Instant::now(),
                count: 0,
            }),
        }
    }

    /// Reserve a request slot.
    ///
    /// The returned permit must be held for the duration of the request; it
    /// is released on drop.
    pub fn acquire(&self) -> Result<SemaphorePermit<'_>, McpError> {
        {
            let mut window = self.window.lock().expect("rate window poisoned");
            if window.start.elapsed() >= RPC_WINDOW {
                window.start = Instant::now();
                window.count = 0;
            }
            if window.count >= MAX_VIEW_RPC_PER_MINUTE {
                return Err(McpError::LimitExceeded {
                    kind: "rpc_rate",
                    limit: MAX_VIEW_RPC_PER_MINUTE as usize,
                });
            }
            window.count += 1;
        }

        self.concurrent.try_acquire().map_err(|_| McpError::LimitExceeded {
            kind: "rpc_concurrency",
            limit: MAX_VIEW_CONCURRENT_RPCS,
        })
    }
}

impl Default for ViewRpcLimiter {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn modern_meta_takes_precedence() {
        let meta = json!({
            "ui": {
                "resourceUri": "ui://modern/app.html",
                "domain": "modern.example.com",
                "prefersBorder": false,
                "csp": { "connectDomains": ["https://api.example.com"] }
            },
            "ui/resourceUri": "ui://legacy/app.html",
            "ui/domain": "legacy.example.com"
        });

        let ui = normalize_ui_meta(Some(&meta)).unwrap();
        assert_eq!(ui.resource_uri, "ui://modern/app.html");
        assert_eq!(ui.domain.as_deref(), Some("modern.example.com"));
        assert_eq!(ui.prefers_border, Some(false));
        assert!(ui.csp.is_some());
        assert_eq!(ui.raw, meta);
    }

    #[test]
    fn legacy_meta_fills_missing_fields() {
        let meta = json!({
            "ui": { "prefersBorder": true },
            "ui/resourceUri": "ui://legacy/app.html",
            "ui/domain": "legacy.example.com"
        });

        let ui = normalize_ui_meta(Some(&meta)).unwrap();
        assert_eq!(ui.resource_uri, "ui://legacy/app.html");
        assert_eq!(ui.domain.as_deref(), Some("legacy.example.com"));
        assert_eq!(ui.prefers_border, Some(true));
    }

    #[test]
    fn defensive_dotted_key_is_accepted() {
        let meta = json!({ "ui.resourceUri": "ui://defensive/app.html" });
        let ui = normalize_ui_meta(Some(&meta)).unwrap();
        assert_eq!(ui.resource_uri, "ui://defensive/app.html");
    }

    #[test]
    fn meta_without_resource_uri_is_not_an_app() {
        assert!(normalize_ui_meta(None).is_none());
        assert!(normalize_ui_meta(Some(&json!({ "traceId": "abc" }))).is_none());
        assert!(normalize_ui_meta(Some(&json!({ "ui": { "domain": "example.com" } }))).is_none());
        assert!(normalize_ui_meta(Some(&json!({ "ui": "not-an-object" }))).is_none());
    }

    #[test]
    fn non_string_resource_uri_is_rejected() {
        assert!(normalize_ui_meta(Some(&json!({ "ui": { "resourceUri": 42 } }))).is_none());
    }
}
