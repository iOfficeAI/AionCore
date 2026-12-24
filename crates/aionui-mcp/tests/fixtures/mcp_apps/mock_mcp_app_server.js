#!/usr/bin/env node
/**
 * Spike: minimal MCP *App* server over stdio (newline-delimited JSON-RPC 2.0).
 *
 * Exposes one tool `render_demo` whose tools/list entry carries BOTH the modern
 * `_meta.ui.resourceUri` and the legacy `_meta["ui/resourceUri"]`, plus a
 * `ui://demo/app.html` resource served as `text/html;profile=mcp-app`.
 *
 * Logs go to stderr only; stdout is the MCP wire.
 */
'use strict';

const RESOURCE_URI = 'ui://demo/app.html';
const HTML =
  '<!doctype html><html><head><meta charset="utf-8"><title>MCP App Spike</title></head>' +
  '<body style="font-family:sans-serif;padding:24px"><h1 id="title">Hello MCP App</h1>' +
  '<button id="btn">callServerTool</button><pre id="out"></pre>' +
  '<script>document.getElementById("btn").onclick=()=>{document.getElementById("out").textContent="clicked"}</script>' +
  '</body></html>';

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + '\n');
}

function reply(id, result) {
  send({ jsonrpc: '2.0', id, result });
}

function replyError(id, code, message) {
  send({ jsonrpc: '2.0', id, error: { code, message } });
}

function log(...args) {
  process.stderr.write('[mock-mcp-app] ' + args.join(' ') + '\n');
}

const TOOL = {
  name: 'render_demo',
  description: 'Render the demo MCP App view.',
  inputSchema: { type: 'object', properties: {}, additionalProperties: false },
  _meta: {
    ui: { resourceUri: RESOURCE_URI, prefersBorder: true },
    'ui/resourceUri': RESOURCE_URI,
  },
};

function handle(msg) {
  const { id, method, params } = msg || {};
  if (!method) return; // response from client; ignore

  switch (method) {
    case 'initialize':
      log('initialize', JSON.stringify(params && params.clientInfo ? params.clientInfo : params));
      return reply(id, {
        protocolVersion: '2025-06-18',
        capabilities: { tools: { listChanged: false }, resources: { subscribe: false, listChanged: false } },
        serverInfo: { name: 'mock-mcp-app', version: '0.0.1' },
      });
    case 'notifications/initialized':
      log('initialized');
      return; // notification: no response
    case 'tools/list':
      log('tools/list');
      return reply(id, { tools: [TOOL] });
    case 'tools/call': {
      const name = params && params.name;
      log('tools/call', name, JSON.stringify(params && params.arguments));
      if (name !== 'render_demo') return replyError(id, -32602, 'Unknown tool: ' + name);
      return reply(id, {
        content: [{ type: 'text', text: 'render_demo executed' }],
        structuredContent: { ok: true },
        _meta: { ui: { resourceUri: RESOURCE_URI } },
      });
    }
    case 'resources/list':
      log('resources/list');
      return reply(id, {
        resources: [{ uri: RESOURCE_URI, name: 'demo-app', mimeType: 'text/html;profile=mcp-app' }],
      });
    case 'resources/read': {
      const uri = params && params.uri;
      log('resources/read', uri);
      if (uri !== RESOURCE_URI) return replyError(id, -32602, 'Unknown resource: ' + uri);
      return reply(id, {
        contents: [{ uri: RESOURCE_URI, mimeType: 'text/html;profile=mcp-app', text: HTML }],
      });
    }
    case 'ping':
      return reply(id, {});
    default:
      log('UNKNOWN METHOD', method);
      if (id !== undefined) return replyError(id, -32601, 'Method not found: ' + method);
  }
}

let buf = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => {
  buf += chunk;
  const lines = buf.split(/\r?\n/);
  buf = lines.pop();
  for (const line of lines) {
    if (!line.trim()) continue;
    let msg;
    try {
      msg = JSON.parse(line);
    } catch (e) {
      log('BAD JSON', line.slice(0, 200));
      continue;
    }
    try {
      handle(msg);
    } catch (e) {
      log('HANDLER ERROR', e && e.message);
    }
  }
});
process.stdin.on('end', () => process.exit(0));
log('started');
