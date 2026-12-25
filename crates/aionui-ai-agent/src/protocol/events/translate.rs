use agent_client_protocol::schema::v1::{
    ContentBlock, EmbeddedResource, EmbeddedResourceResource, PermissionOption,
    PermissionOptionKind as SdkPermissionOptionKind, RequestPermissionRequest, SessionNotification, SessionUpdate,
    ToolCallContent as SdkToolCallContent, ToolCallLocation as SdkToolCallLocation,
    ToolCallStatus as SdkToolCallStatus, ToolCallUpdate as SdkToolCallUpdate, ToolKind as SdkToolKind,
};
use tracing::debug;

use super::permission::{
    AcpPermissionEventData, AcpPermissionOptionData, AcpPermissionOptionKind, AcpPermissionRequestData,
    AcpPermissionToolCall,
};
use super::session_updates::{AvailableCommandsEventData, PlanEventData, ThinkingEventData};
use super::tool_call::{
    AcpToolCallContentItem, AcpToolCallEventData, AcpToolCallKind, AcpToolCallLocationItem,
    AcpToolCallSessionUpdateKind, AcpToolCallStatus, AcpToolCallTextBlock, AcpToolCallTextBlockType,
    AcpToolCallUpdateData, McpAppRef,
};
use super::{AgentStreamEvent, TextEventData};

/// Convert an SDK [`SessionNotification`] into zero or more [`AgentStreamEvent`]s.
pub(crate) fn session_notification_to_events(notif: &SessionNotification) -> Vec<AgentStreamEvent> {
    let session_id = notif.session_id.to_string();
    let mut events = Vec::new();

    match &notif.update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            if let ContentBlock::Text(text) = &chunk.content {
                events.push(AgentStreamEvent::Text(TextEventData {
                    content: text.text.clone(),
                }));
            }
        }

        SessionUpdate::AgentThoughtChunk(chunk) => {
            if let ContentBlock::Text(text) = &chunk.content {
                events.push(AgentStreamEvent::Thinking(ThinkingEventData {
                    content: text.text.clone(),
                    subject: None,
                    duration: None,
                    status: Some("in_progress".into()),
                }));
            }
        }

        SessionUpdate::UserMessageChunk(_chunk) => {}

        SessionUpdate::ToolCall(tc) => {
            events.push(AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
                session_id,
                update: AcpToolCallUpdateData {
                    session_update: AcpToolCallSessionUpdateKind::ToolCall,
                    tool_call_id: tc.tool_call_id.to_string(),
                    status: Some(map_sdk_tool_status(&tc.status)),
                    title: Some(tc.title.clone()),
                    kind: Some(map_sdk_tool_kind(&tc.kind)),
                    raw_input: tc.raw_input.clone(),
                    raw_output: None,
                    content: map_tool_call_content(&tc.content),
                    locations: map_tool_call_locations(&tc.locations),
                    ui: extract_mcp_app_ref(tc.meta.as_ref(), tc.raw_output.as_ref()),
                },
                meta: tc.meta.clone(),
            }));
        }

        SessionUpdate::ToolCallUpdate(tcu) => {
            let mut raw_output = sanitize_raw_output(tcu.fields.raw_output.clone());
            let status = normalize_tool_status(tcu.fields.status.as_ref(), raw_output.as_ref());
            normalize_raw_output_status(&mut raw_output, status.as_ref());
            let ui = extract_mcp_app_ref(tcu.meta.as_ref(), raw_output.as_ref());

            events.push(AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
                session_id,
                update: AcpToolCallUpdateData {
                    session_update: AcpToolCallSessionUpdateKind::ToolCallUpdate,
                    tool_call_id: tcu.tool_call_id.to_string(),
                    status,
                    title: tcu.fields.title.clone(),
                    kind: tcu.fields.kind.as_ref().map(map_sdk_tool_kind),
                    raw_input: tcu.fields.raw_input.clone(),
                    raw_output,
                    content: tcu
                        .fields
                        .content
                        .as_ref()
                        .and_then(|content| map_tool_call_content(content)),
                    locations: tcu
                        .fields
                        .locations
                        .as_ref()
                        .and_then(|locations| map_tool_call_locations(locations)),
                    ui,
                },
                meta: tcu.meta.clone(),
            }));
        }

        SessionUpdate::Plan(plan) => {
            let entries: Vec<serde_json::Value> = plan
                .entries
                .iter()
                .map(|e| serde_json::to_value(e).unwrap_or_default())
                .collect();

            events.push(AgentStreamEvent::Plan(PlanEventData {
                session_id: Some(session_id),
                entries,
            }));
        }

        SessionUpdate::AvailableCommandsUpdate(update) => {
            events.push(AgentStreamEvent::AvailableCommands(AvailableCommandsEventData {
                commands: update.available_commands.clone(),
            }));
        }

        SessionUpdate::CurrentModeUpdate(update) => {
            events.push(AgentStreamEvent::AcpModeInfo(
                serde_json::to_value(update).unwrap_or_default(),
            ));
        }

        SessionUpdate::ConfigOptionUpdate(update) => {
            events.push(AgentStreamEvent::AcpConfigOption(
                serde_json::to_value(update).unwrap_or_default(),
            ));
        }

        SessionUpdate::SessionInfoUpdate(update) => {
            events.push(AgentStreamEvent::AcpSessionInfo(
                serde_json::to_value(update).unwrap_or_default(),
            ));
        }

        SessionUpdate::UsageUpdate(update) => {
            events.push(AgentStreamEvent::AcpContextUsage(
                serde_json::to_value(update).unwrap_or_default(),
            ));
        }
        _ => {
            debug!("Unknown SessionUpdate variant received, skipping");
        }
    }

    events
}

pub(crate) fn permission_request_to_event_data(request: &RequestPermissionRequest) -> AcpPermissionEventData {
    AcpPermissionEventData::Request(AcpPermissionRequestData {
        session_id: request.session_id.to_string(),
        tool_call: map_permission_tool_call(&request.tool_call),
        options: request.options.iter().map(map_permission_option).collect(),
        meta: request.meta.clone(),
    })
}

fn map_sdk_tool_status(sdk: &SdkToolCallStatus) -> AcpToolCallStatus {
    match sdk {
        SdkToolCallStatus::Pending => AcpToolCallStatus::Pending,
        SdkToolCallStatus::InProgress => AcpToolCallStatus::InProgress,
        SdkToolCallStatus::Completed => AcpToolCallStatus::Completed,
        SdkToolCallStatus::Failed => AcpToolCallStatus::Failed,
        _ => AcpToolCallStatus::Pending,
    }
}

const ACP_RAW_OUTPUT_INLINE_IMAGE_LIMIT: usize = 64 * 1024;

fn sanitize_raw_output(raw_output: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let mut value = raw_output?;
    sanitize_inline_image_result(&mut value);
    Some(value)
}

fn sanitize_inline_image_result(value: &mut serde_json::Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };

    let saved_path = obj
        .get("saved_path")
        .and_then(|v| v.as_str())
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    // Strip any oversized inline-image `result` regardless of whether the image was
    // saved to disk. Older codex versions and interrupted/failed generations may emit
    // the multi-MB base64 without a `saved_path`; that payload must never reach the
    // WebSocket broadcast or SQLite either. `saved_path` only decides whether we attach
    // the structured `image { path, mime_type, source }` object below.
    let should_omit = obj
        .get("result")
        .and_then(|v| v.as_str())
        .map(is_probably_inline_image_result)
        .unwrap_or(false);

    if !should_omit {
        if obj.get("image").is_none()
            && let Some(path) = saved_path.as_deref().filter(|path| is_probably_image_path(path))
        {
            insert_image_output(obj, path);
        }
        return;
    }

    let result_len = obj.get("result").and_then(|v| v.as_str()).map(str::len).unwrap_or(0);
    obj.remove("result");
    obj.insert("result_omitted".to_owned(), serde_json::Value::Bool(true));
    obj.insert(
        "result_omitted_reason".to_owned(),
        serde_json::Value::String("image_base64".to_owned()),
    );
    obj.insert(
        "result_bytes".to_owned(),
        serde_json::Value::Number(serde_json::Number::from(result_len)),
    );

    if let Some(path) = saved_path {
        insert_image_output(obj, &path);
    }
}

fn is_probably_inline_image_result(value: &str) -> bool {
    value.len() > ACP_RAW_OUTPUT_INLINE_IMAGE_LIMIT
        && (value.starts_with("iVBORw0KGgo")
            || value.starts_with("/9j/")
            || value.starts_with("UklGR")
            || value.starts_with("data:image/"))
}

fn mime_type_from_image_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else {
        "image/png"
    }
}

fn is_probably_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

fn insert_image_output(obj: &mut serde_json::Map<String, serde_json::Value>, path: &str) {
    let mime_type = mime_type_from_image_path(path);
    obj.insert(
        "image".to_owned(),
        serde_json::json!({
            "path": path,
            "mime_type": mime_type,
            "source": "codex_image_generation"
        }),
    );
}

fn normalize_tool_status(
    sdk_status: Option<&SdkToolCallStatus>,
    raw_output: Option<&serde_json::Value>,
) -> Option<AcpToolCallStatus> {
    let image_saved = raw_output
        .and_then(|v| v.get("image"))
        .and_then(|v| v.get("path"))
        .and_then(|v| v.as_str())
        .filter(|path| !path.is_empty())
        .is_some();

    // Only force `completed` when the image is on disk AND the agent did not already
    // report a terminal status. Codex stalls by leaving the final event as
    // `generating`/`in_progress`, but a genuine `failed` must be preserved as-is.
    match (image_saved, sdk_status.map(map_sdk_tool_status)) {
        (true, None | Some(AcpToolCallStatus::Pending | AcpToolCallStatus::InProgress)) => {
            Some(AcpToolCallStatus::Completed)
        }
        (_, status) => status,
    }
}

fn normalize_raw_output_status(raw_output: &mut Option<serde_json::Value>, status: Option<&AcpToolCallStatus>) {
    let Some(AcpToolCallStatus::Completed) = status else {
        return;
    };
    let Some(obj) = raw_output.as_mut().and_then(|v| v.as_object_mut()) else {
        return;
    };
    obj.insert("status".to_owned(), serde_json::Value::String("completed".to_owned()));
}

fn map_sdk_tool_kind(kind: &SdkToolKind) -> AcpToolCallKind {
    match kind {
        SdkToolKind::Read | SdkToolKind::Search => AcpToolCallKind::Read,
        SdkToolKind::Edit | SdkToolKind::Delete | SdkToolKind::Move => AcpToolCallKind::Edit,
        SdkToolKind::Execute
        | SdkToolKind::Think
        | SdkToolKind::Fetch
        | SdkToolKind::SwitchMode
        | SdkToolKind::Other
        | _ => AcpToolCallKind::Execute,
    }
}

fn map_sdk_permission_option_kind(kind: SdkPermissionOptionKind) -> AcpPermissionOptionKind {
    match kind {
        SdkPermissionOptionKind::AllowOnce => AcpPermissionOptionKind::AllowOnce,
        SdkPermissionOptionKind::AllowAlways => AcpPermissionOptionKind::AllowAlways,
        SdkPermissionOptionKind::RejectOnce => AcpPermissionOptionKind::RejectOnce,
        SdkPermissionOptionKind::RejectAlways => AcpPermissionOptionKind::RejectAlways,
        _ => AcpPermissionOptionKind::RejectOnce,
    }
}

fn map_permission_tool_call(tool_call: &SdkToolCallUpdate) -> AcpPermissionToolCall {
    AcpPermissionToolCall {
        tool_call_id: tool_call.tool_call_id.to_string(),
        status: tool_call.fields.status.as_ref().map(map_sdk_tool_status),
        title: tool_call.fields.title.clone(),
        kind: tool_call.fields.kind.as_ref().map(map_sdk_tool_kind),
        raw_input: tool_call.fields.raw_input.clone(),
        raw_output: tool_call.fields.raw_output.clone(),
        content: tool_call
            .fields
            .content
            .as_ref()
            .and_then(|content| map_tool_call_content(content)),
        locations: tool_call
            .fields
            .locations
            .as_ref()
            .and_then(|locations| map_tool_call_locations(locations)),
        meta: tool_call.meta.clone(),
    }
}

fn map_permission_option(option: &PermissionOption) -> AcpPermissionOptionData {
    AcpPermissionOptionData {
        option_id: option.option_id.to_string(),
        name: option.name.clone(),
        kind: map_sdk_permission_option_kind(option.kind),
        meta: option.meta.clone(),
    }
}

fn map_tool_call_content(content: &[SdkToolCallContent]) -> Option<Vec<AcpToolCallContentItem>> {
    let items: Vec<AcpToolCallContentItem> = content
        .iter()
        .filter_map(|item| match item {
            SdkToolCallContent::Content(content) => match &content.content {
                ContentBlock::Text(text) => Some(AcpToolCallContentItem::Content {
                    content: AcpToolCallTextBlock {
                        block_type: AcpToolCallTextBlockType::Text,
                        text: text.text.clone(),
                    },
                }),
                ContentBlock::ResourceLink(link) => Some(AcpToolCallContentItem::ResourceLink {
                    uri: link.uri.clone(),
                    name: link.name.clone(),
                    mime_type: link.mime_type.clone(),
                    description: link.description.clone(),
                    meta: link.meta.clone().map(serde_json::Value::Object),
                }),
                ContentBlock::Resource(resource) => map_embedded_resource(resource),
                _ => None,
            },
            SdkToolCallContent::Diff(diff) => Some(AcpToolCallContentItem::Diff {
                path: diff.path.to_string_lossy().into_owned(),
                old_text: diff.old_text.clone(),
                new_text: diff.new_text.clone(),
            }),
            SdkToolCallContent::Terminal(_) => None,
            _ => None,
        })
        .collect();

    if items.is_empty() { None } else { Some(items) }
}

/// Map an embedded resource block onto the wire item, keeping its payload and
/// `_meta` (an MCP App may embed its `ui://` document here).
fn map_embedded_resource(resource: &EmbeddedResource) -> Option<AcpToolCallContentItem> {
    match &resource.resource {
        EmbeddedResourceResource::TextResourceContents(text) => Some(AcpToolCallContentItem::Resource {
            uri: text.uri.clone(),
            mime_type: text.mime_type.clone(),
            text: Some(text.text.clone()),
            blob: None,
            meta: text.meta.clone().map(serde_json::Value::Object),
        }),
        EmbeddedResourceResource::BlobResourceContents(blob) => Some(AcpToolCallContentItem::Resource {
            uri: blob.uri.clone(),
            mime_type: blob.mime_type.clone(),
            text: None,
            blob: Some(blob.blob.clone()),
            meta: blob.meta.clone().map(serde_json::Value::Object),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// MCP App detection
// ---------------------------------------------------------------------------

/// Extract the MCP App binding for a tool call, if any.
///
/// The adapters used by P1 drop MCP tool `_meta`, so the only reliable
/// signal is the namespaced tool name `mcp__<server>__<tool>` carried in
/// `_meta.claudeCode.toolName`.  When an adapter does forward `_meta.ui`
/// (modern) or `_meta["ui/resourceUri"]` (legacy), the resource URI is
/// attached too; a `rawOutput` that embeds the MCP tool result's `_meta` is
/// accepted as a last resort.
fn extract_mcp_app_ref(
    meta: Option<&agent_client_protocol::schema::v1::Meta>,
    raw_output: Option<&serde_json::Value>,
) -> Option<McpAppRef> {
    let meta_value = meta.map(|meta| serde_json::Value::Object(meta.clone()));

    let (server_name, tool_name) = meta_value
        .as_ref()
        .and_then(|meta| meta.pointer("/claudeCode/toolName"))
        .and_then(serde_json::Value::as_str)
        .and_then(parse_mcp_tool_name)?;

    let resource_uri = meta_value
        .as_ref()
        .and_then(resource_uri_from_meta)
        .or_else(|| raw_output.and_then(resource_uri_from_tool_result));

    Some(McpAppRef {
        server_name: Some(server_name),
        tool_name,
        resource_uri,
        title: None,
        meta: meta_value,
    })
}

/// Parse Claude's MCP tool name convention `mcp__<server>__<tool>`.
fn parse_mcp_tool_name(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

/// Read `ui.resourceUri` (modern), `ui/resourceUri` (legacy), or
/// `ui.resourceUri` (defensive) from a `_meta` object.
fn resource_uri_from_meta(meta: &serde_json::Value) -> Option<String> {
    meta.get("ui")
        .and_then(|ui| ui.get("resourceUri"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| meta.get("ui/resourceUri").and_then(serde_json::Value::as_str))
        .or_else(|| meta.get("ui.resourceUri").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
}

/// Pull an app resource URI out of a serialized MCP tool result.
///
/// The adapter forwards `structuredContent` as a JSON string; a future
/// adapter may forward the entire result (including `_meta`) instead.
fn resource_uri_from_tool_result(raw_output: &serde_json::Value) -> Option<String> {
    let parsed = match raw_output {
        serde_json::Value::String(text) => serde_json::from_str::<serde_json::Value>(text).ok()?,
        other => other.clone(),
    };
    resource_uri_from_meta(parsed.get("_meta")?)
}

fn map_tool_call_locations(locations: &[SdkToolCallLocation]) -> Option<Vec<AcpToolCallLocationItem>> {
    (!locations.is_empty()).then(|| {
        locations
            .iter()
            .map(|loc| AcpToolCallLocationItem {
                path: loc.path.to_string_lossy().into_owned(),
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn notification(value: serde_json::Value) -> SessionNotification {
        serde_json::from_value(value).expect("valid ACP notification")
    }

    fn tool_call_events(notification: &SessionNotification) -> Vec<AcpToolCallEventData> {
        session_notification_to_events(notification)
            .into_iter()
            .filter_map(|event| match event {
                AgentStreamEvent::AcpToolCall(data) => Some(data),
                _ => None,
            })
            .collect()
    }

    // -- Tool name parsing -------------------------------------------------

    #[test]
    fn mcp_tool_name_parses_server_and_tool() {
        assert_eq!(
            parse_mcp_tool_name("mcp__mock-app__render_demo"),
            Some(("mock-app".to_owned(), "render_demo".to_owned()))
        );
        assert_eq!(
            parse_mcp_tool_name("mcp__server__nested_tool"),
            Some(("server".to_owned(), "nested_tool".to_owned()))
        );
    }

    #[test]
    fn non_mcp_tool_names_are_rejected() {
        assert_eq!(parse_mcp_tool_name("Read"), None);
        assert_eq!(parse_mcp_tool_name("mcp__"), None);
        assert_eq!(parse_mcp_tool_name("mcp__server"), None);
        assert_eq!(parse_mcp_tool_name("mcp____tool"), None);
        assert_eq!(parse_mcp_tool_name(""), None);
    }

    // -- ui extraction -----------------------------------------------------

    #[test]
    fn tool_call_emits_ui_ref_from_claude_meta() {
        let events = tool_call_events(&notification(json!({
            "sessionId": "session-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "mock-app: render_demo",
                "kind": "other",
                "status": "pending",
                "rawInput": {},
                "content": [],
                "_meta": { "claudeCode": { "toolName": "mcp__mock-app__render_demo" } }
            }
        })));

        let ui = events[0]
            .update
            .ui
            .as_ref()
            .expect("tool call should carry the app ref");
        assert_eq!(ui.server_name.as_deref(), Some("mock-app"));
        assert_eq!(ui.tool_name, "render_demo");
        assert!(ui.resource_uri.is_none(), "P1 adapters drop _meta.ui");
        assert_eq!(
            ui.meta.as_ref().unwrap()["claudeCode"]["toolName"],
            "mcp__mock-app__render_demo"
        );
    }

    #[test]
    fn non_mcp_tool_call_has_no_ui_ref() {
        let events = tool_call_events(&notification(json!({
            "sessionId": "session-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "Read",
                "kind": "read",
                "status": "pending",
                "content": []
            }
        })));
        assert!(events[0].update.ui.is_none());
    }

    #[test]
    fn modern_ui_meta_is_attached() {
        let events = tool_call_events(&notification(json!({
            "sessionId": "session-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "render",
                "kind": "other",
                "status": "pending",
                "content": [],
                "_meta": {
                    "claudeCode": { "toolName": "mcp__demo__render" },
                    "ui": { "resourceUri": "ui://demo/app.html" }
                }
            }
        })));
        assert_eq!(
            events[0].update.ui.as_ref().unwrap().resource_uri.as_deref(),
            Some("ui://demo/app.html")
        );
    }

    #[test]
    fn legacy_ui_resource_uri_is_attached() {
        let events = tool_call_events(&notification(json!({
            "sessionId": "session-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "render",
                "kind": "other",
                "status": "pending",
                "content": [],
                "_meta": {
                    "claudeCode": { "toolName": "mcp__demo__render" },
                    "ui/resourceUri": "ui://demo/app.html"
                }
            }
        })));
        assert_eq!(
            events[0].update.ui.as_ref().unwrap().resource_uri.as_deref(),
            Some("ui://demo/app.html")
        );
    }

    #[test]
    fn tool_result_meta_resource_uri_is_attached() {
        let events = tool_call_events(&notification(json!({
            "sessionId": "session-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "completed",
                "rawOutput": "{\"_meta\":{\"ui\":{\"resourceUri\":\"ui://demo/app.html\"}}}",
                "_meta": { "claudeCode": { "toolName": "mcp__demo__render" } }
            }
        })));
        assert_eq!(
            events[0].update.ui.as_ref().unwrap().resource_uri.as_deref(),
            Some("ui://demo/app.html")
        );
    }

    #[test]
    fn tool_result_without_meta_has_no_resource_uri() {
        let events = tool_call_events(&notification(json!({
            "sessionId": "session-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "completed",
                "rawOutput": "{\"ok\":true}",
                "_meta": { "claudeCode": { "toolName": "mcp__demo__render" } }
            }
        })));
        let ui = events[0].update.ui.as_ref().unwrap();
        assert_eq!(ui.tool_name, "render");
        assert!(ui.resource_uri.is_none());
    }

    // -- resource content items -------------------------------------------

    #[test]
    fn resource_link_content_is_mapped() {
        let content: Vec<SdkToolCallContent> = serde_json::from_value(json!([{
            "type": "content",
            "content": {
                "type": "resource_link",
                "uri": "ui://demo/app.html",
                "name": "demo",
                "mimeType": "text/html;profile=mcp-app",
                "_meta": { "ui": { "domain": "demo.example.com" } }
            }
        }]))
        .unwrap();

        match &map_tool_call_content(&content).unwrap()[0] {
            AcpToolCallContentItem::ResourceLink {
                uri,
                name,
                mime_type,
                meta,
                ..
            } => {
                assert_eq!(uri, "ui://demo/app.html");
                assert_eq!(name, "demo");
                assert_eq!(mime_type.as_deref(), Some("text/html;profile=mcp-app"));
                assert_eq!(meta.as_ref().unwrap()["ui"]["domain"], "demo.example.com");
            }
            other => panic!("expected ResourceLink, got {other:?}"),
        }
    }

    #[test]
    fn embedded_text_resource_is_mapped() {
        let content: Vec<SdkToolCallContent> = serde_json::from_value(json!([{
            "type": "content",
            "content": {
                "type": "resource",
                "resource": {
                    "text": "<html></html>",
                    "uri": "ui://demo/app.html",
                    "mimeType": "text/html;profile=mcp-app"
                }
            }
        }]))
        .unwrap();

        match &map_tool_call_content(&content).unwrap()[0] {
            AcpToolCallContentItem::Resource {
                uri,
                mime_type,
                text,
                blob,
                ..
            } => {
                assert_eq!(uri, "ui://demo/app.html");
                assert_eq!(mime_type.as_deref(), Some("text/html;profile=mcp-app"));
                assert_eq!(text.as_deref(), Some("<html></html>"));
                assert!(blob.is_none());
            }
            other => panic!("expected Resource, got {other:?}"),
        }
    }

    #[test]
    fn embedded_blob_resource_is_mapped() {
        let content: Vec<SdkToolCallContent> = serde_json::from_value(json!([{
            "type": "content",
            "content": {
                "type": "resource",
                "resource": {
                    "blob": "aGVsbG8=",
                    "uri": "ui://demo/icon.png",
                    "mimeType": "image/png"
                }
            }
        }]))
        .unwrap();

        match &map_tool_call_content(&content).unwrap()[0] {
            AcpToolCallContentItem::Resource { text, blob, .. } => {
                assert!(text.is_none());
                assert_eq!(blob.as_deref(), Some("aGVsbG8="));
            }
            other => panic!("expected Resource, got {other:?}"),
        }
    }

    // -- captured adapter evidence ----------------------------------------

    #[test]
    fn captured_mcp_app_events_carry_ui_ref() {
        let raw = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mcp_apps/acp_events_capture.json"
        ));
        let notifications: Vec<SessionNotification> = serde_json::from_str(raw).expect("valid capture");
        assert_eq!(notifications.len(), 22, "capture was taken on 2026-12-21");

        let mut with_ui = Vec::new();
        for notification in &notifications {
            for event in tool_call_events(notification) {
                if let Some(ui) = event.update.ui {
                    with_ui.push(ui);
                }
            }
        }

        // The capture has one `tool_call`, two `tool_call_update`s (an
        // intermediate toolResponse frame and the terminal one), and every
        // frame repeats `_meta.claudeCode.toolName`.
        assert_eq!(with_ui.len(), 3, "every MCP tool frame carries the app ref");
        for ui in &with_ui {
            assert_eq!(ui.server_name.as_deref(), Some("mock-app"));
            assert_eq!(ui.tool_name, "render_demo");
            assert!(ui.resource_uri.is_none(), "the adapter drops _meta.ui");
        }
    }
}
