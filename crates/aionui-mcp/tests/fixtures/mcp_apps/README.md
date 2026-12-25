# MCP Apps — captured ACP evidence

Captured **2026-12-21** against:

- kscc **1.3.8** (`C:\Users\KC\.local\node_modules\@kc\kscc\kscc.exe`)
- `@agentclientprotocol/claude-agent-acp` **0.118.1**
- mock MCP App server: `mock_mcp_app_server.js` — exposes tool `render_demo` with
  `_meta.ui.resourceUri = ui://demo/app.html` (modern) **and** `_meta["ui/resourceUri"]`
  (legacy), plus a `text/html;profile=mcp-app` resource.

## Finding

**ACP does NOT forward the MCP tool's `_meta` to the client.** `tool_call._meta` only
carries the adapter's own `claudeCode` fields:

```json
{"_meta":{"claudeCode":{"toolName":"mcp__mock-app__render_demo"}},"toolCallId":"call_5e3da81db2564b1b9ff7e437","sessionUpdate":"tool_call","name":"mcp__mock-app__render_demo","rawInput":{},"status":"pending","title":"mock-app: render_demo","kind":"other","content":[]}
```

`tool_call_update` on completion carries `rawOutput` (structuredContent serialized as a
JSON string) and text content — but still no UI metadata:

```json
{"_meta":{"claudeCode":{"toolName":"mcp__mock-app__render_demo"}},"sessionUpdate":"tool_call_update","status":"completed","rawOutput":"{\"ok\":true}","content":[{"type":"content","content":{"type":"text","text":"{\"ok\":true}"}}]}
```

## Consequences for P1

- Route MCP App views by **tool-name catalog matching**, not `_meta` passthrough.
- The ACP tool name is namespaced: `mcp__<server>__<tool>` (verified above) — parse it to
  derive `server_name` + `tool_name`. Keep the raw name as a fallback key.
- Full capture (22 events): `crates/aionui-ai-agent/tests/fixtures/mcp_apps/acp_events_capture.json`
  (regression fixture for `aionui-ai-agent`'s ACP translation).

## Repro notes

Driver sequence: `initialize` → `session/new` → `session/prompt`.

- `session/new` must pass
  `_meta.claudeCode.options.mcpServersDelivery = "argv"` — the adapter default
  (`initialize`, i.e. `--await-initialize`) requires Claude Code ≥ 2.1.326 and kscc 1.3.8
  rejects the flag.
- Auto-approve `session/request_permission` (choose an `allow*` option) or the turn stalls.
