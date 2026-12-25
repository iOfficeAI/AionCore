use agent_client_protocol::schema::v1::Meta as SdkMeta;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Data for the `ToolCall` event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEventData {
    pub call_id: String,
    /// Skipped when empty: downstream storage merges frames with RFC 7396
    /// merge-patch, so an empty name would ERASE the stored one (the terminal
    /// ToolResult and turn-end closes legitimately carry no name).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Skipped when null for the same reason: a null would DELETE the stored
    /// arguments under merge-patch semantics.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub args: serde_json::Value,
    pub status: ToolCallStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The `call_id` of the Task/Agent call this call runs INSIDE (claude's
    /// frame-level `parent_tool_use_id`); `None` = the main agent's own call.
    /// Lets the frontend group/indent a subagent's internal steps under its
    /// launching Task row. Skipped when `None` (merge-patch: the terminal
    /// ToolResult frame legitimately repeats the call without it, and a null
    /// would DELETE the stored attribution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpToolCallEventData {
    pub session_id: String,
    pub update: AcpToolCallUpdateData,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<SdkMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpToolCallUpdateData {
    #[serde(rename = "sessionUpdate")]
    pub session_update: AcpToolCallSessionUpdateKind,
    pub tool_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<AcpToolCallStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<AcpToolCallKind>,
    #[serde(rename = "rawInput", skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(rename = "rawOutput", skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<AcpToolCallContentItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<AcpToolCallLocationItem>>,
    /// Set when this tool call is backed by an MCP App view.
    ///
    /// Skipped when `None` (merge-patch semantics: later update frames
    /// legitimately repeat the call without it, and a null would DELETE the
    /// stored attribution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<McpAppRef>,
}

/// A tool call that renders an MCP App view.
///
/// The adapters used by P1 drop MCP tool `_meta`, so `resource_uri` is often
/// absent; the renderer then resolves the app from the catalog by
/// `server_name` + `tool_name`.  Tool names arrive in Claude's MCP convention
/// `mcp__<server>__<tool>` (see
/// `crates/aionui-mcp/tests/fixtures/mcp_apps/README.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpAppRef {
    /// MCP server name parsed from `mcp__<server>__<tool>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// MCP tool name (the `<tool>` part).
    pub tool_name: String,
    /// `ui://` resource advertised through `_meta.ui`; `None` when the
    /// adapter dropped it.
    #[serde(rename = "resourceUri", default, skip_serializing_if = "Option::is_none")]
    pub resource_uri: Option<String>,
    /// Display title the MCP server gave the tool, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Raw `_meta` object, preserved verbatim for the view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolCallSessionUpdateKind {
    ToolCall,
    ToolCallUpdate,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolCallKind {
    Read,
    Edit,
    Execute,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpToolCallContentItem {
    Content {
        content: AcpToolCallTextBlock,
    },
    Diff {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        new_text: String,
    },
    /// A reference to a resource the agent can read (e.g. an MCP App view).
    ResourceLink {
        uri: String,
        name: String,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
    /// Resource contents embedded directly in the tool result.
    Resource {
        uri: String,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        blob: Option<String>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpToolCallTextBlock {
    #[serde(rename = "type")]
    pub block_type: AcpToolCallTextBlockType,
    pub text: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolCallTextBlockType {
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpToolCallLocationItem {
    pub path: String,
}

/// Status of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Completed,
    Error,
    /// The turn ended (cancel/crash) while this call was still open, so no
    /// terminal ToolResult will ever arrive; emitted by the fold layer to
    /// close the call instead of leaving it `Running` forever.
    Canceled,
}

/// Status vocabulary of a `tool_group` ENTRY.
///
/// Deliberately NOT [`ToolCallStatus`]: the two channels have different wire
/// vocabularies on the frontend, and mixing them silently breaks the group.
///
/// - `tool_call` entries go through `normalizeToolCallStatus`, whose arms are
///   lowercase (`running` / `completed` / `error` / `canceled`) — matching
///   `ToolCallStatus`'s `rename_all = "snake_case"`.
/// - `tool_group` entries go through `normalizeToolGroupStatus`, whose arms are
///   the Gemini PascalCase set below, and whose `default:` arm returns
///   **`running`**.
///
/// So a snake_case value here does not merely render oddly — it misses every arm,
/// falls to `default:`, and pins the entry to a permanent spinner. It also keeps
/// `hasRunningToolMessages` true forever, which lights the conversation's running
/// indicator with nothing to ever clear it. (The frontend type is
/// `IMessageToolGroup['content'][number]['status']`.)
///
/// `ToolGroupEntry` previously reused `ToolCallStatus`; that was latent because no
/// production code emitted a `ToolGroup` — only a relay test did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolGroupStatus {
    Pending,
    Confirming,
    Executing,
    Success,
    Error,
    Canceled,
}

impl ToolGroupStatus {
    /// Terminal = the entry will not change again (drives the group row's
    /// persisted `finish` status).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Success | Self::Error | Self::Canceled)
    }
}

/// A single entry in a `ToolGroup` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolGroupEntry {
    pub call_id: String,
    pub name: String,
    pub status: ToolGroupStatus,
    #[serde(default)]
    pub description: Option<String>,
}
