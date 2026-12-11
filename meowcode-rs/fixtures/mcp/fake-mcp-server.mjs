#!/usr/bin/env node
/**
 * 本地假 MCP 服务器：stdio JSON-RPC / Streamable HTTP / 旧版 SSE 三种形态。
 *
 * 只监听 127.0.0.1，不碰真实网络；Node 录制（`scripts/rust-mcp-contract.mjs`）与 Rust 契约
 * 测试连的是**同一份脚本**，所以两边的可观测行为可以直接逐字节比。
 *
 * 用法：
 *   node fake-mcp-server.mjs stdio
 *   node fake-mcp-server.mjs http  [--port=0]     # 监听端口以 `{"port":N}` 打到 stdout
 *   node fake-mcp-server.mjs sse   [--port=0]
 *
 * 环境变量：
 *   FAKE_MCP_LOG            追加写 JSONL 的线路日志（收到的消息 / HTTP 形状）
 *   FAKE_MCP_MODE           http 模式下请求的响应形态：json（默认）| sse
 *   FAKE_MCP_PROTO          initialize 回的 protocolVersion（默认 2025-06-18）
 *   FAKE_MCP_UNAUTHORIZED   置 1：HTTP 一律 401
 *   FAKE_MCP_EXIT_AFTER     处理完 N 条消息后直接退出（断连用例）
 *   FAKE_MCP_WATCHDOG_MS    兜底自杀时间（避免失败的连接把子进程留到天荒地老）
 */
import { createServer } from "node:http";
import { appendFileSync } from "node:fs";

const mode = process.argv[2] ?? "stdio";
const portArg = process.argv.find((arg) => arg.startsWith("--port="));
const port = portArg ? Number(portArg.slice("--port=".length)) : 0;

const LOG = process.env.FAKE_MCP_LOG ?? "";
const RESPONSE_MODE = process.env.FAKE_MCP_MODE ?? "json";
const PROTOCOL_VERSION = process.env.FAKE_MCP_PROTO ?? "2025-06-18";
const UNAUTHORIZED = process.env.FAKE_MCP_UNAUTHORIZED === "1";
const EXIT_AFTER = Number(process.env.FAKE_MCP_EXIT_AFTER ?? "0");
const WATCHDOG_MS = Number(process.env.FAKE_MCP_WATCHDOG_MS ?? "20000");

if (WATCHDOG_MS > 0) {
  setTimeout(() => process.exit(0), WATCHDOG_MS).unref();
}

/** 只记这些头：undici 与 reqwest 各自还会带 accept-encoding / user-agent / host 等。 */
const LOGGED_HEADERS = [
  "accept",
  "content-type",
  "mcp-session-id",
  "mcp-protocol-version",
  "authorization",
  "last-event-id",
];

let handled = 0;

function log(entry) {
  if (!LOG) return;
  appendFileSync(LOG, `${JSON.stringify(entry)}\n`, "utf8");
}

function logHeaders(headers) {
  const out = {};
  for (const name of LOGGED_HEADERS) {
    const value = headers[name];
    if (value !== undefined) out[name] = value;
  }
  return out;
}

// ---------------------------------------------------------------------------
// 固定的工具 / 资源目录（两边看到的是同一份字节）
// ---------------------------------------------------------------------------

const LONG_DESCRIPTION = [
  "Create an issue in the tracker with a title and body.",
  "This paragraph is pure marketing filler about how great the product is and how much time it saves teams.",
  "Use this when you need to file a bug or a feature request from the agent.",
  "Another long paragraph that should not survive the budget at all because it is just noise.",
].join(" ");

const TOOLS = [
  {
    name: "echo",
    description: "Echo a message back. Use this when you need a round trip.",
    inputSchema: {
      type: "object",
      properties: { msg: { type: "string", description: "Message to echo." } },
      required: ["msg"],
    },
    annotations: { readOnlyHint: true },
  },
  { name: "boom", description: "Always fails.", inputSchema: { type: "object", properties: {} } },
  {
    name: "content",
    description: "Returns every content block shape.",
    inputSchema: { type: "object", properties: {} },
  },
  {
    name: "error_result",
    description: "Returns isError.",
    inputSchema: { type: "object", properties: {} },
  },
  { name: "slow", description: "Never answers.", inputSchema: { type: "object", properties: {} } },
  {
    name: "narrate",
    description: LONG_DESCRIPTION,
    inputSchema: {
      type: "object",
      $schema: "https://json-schema.org/draft/2020-12/schema",
      title: "Narrate",
      properties: {
        mode: {
          type: "string",
          title: "Mode",
          description: "How to run it. ".repeat(40),
          enum: ["fast", "safe"],
          examples: ["fast"],
          $comment: "internal",
        },
        nested: {
          type: "object",
          additionalProperties: false,
          properties: {
            level: { type: "integer", minimum: 1, default: 2, description: "Depth." },
            deeper: {
              type: "object",
              properties: {
                deepest: {
                  type: "object",
                  properties: { note: { type: "string", description: "too deep to matter" } },
                },
              },
            },
          },
        },
        list: { type: "array", items: { type: "string", description: "An entry." } },
        choice: { anyOf: [{ type: "string" }, { type: "number" }] },
      },
      required: ["mode"],
    },
  },
  { name: "no_desc", inputSchema: { type: "object", properties: {} } },
];

const RESOURCES_PAGE_1 = {
  resources: [
    { uri: "file:///readme.md", name: "README", mimeType: "text/markdown", size: 12 },
    { uri: "file:///plain.txt", name: "PLAIN" },
    { uri: "file:///bin.dat", name: "BIN", mimeType: "application/octet-stream", size: 2 },
  ],
  nextCursor: "page2",
};
const RESOURCES_PAGE_2 = { resources: [{ uri: "file:///page2.txt", name: "PAGE2" }] };

function readResource(uri) {
  switch (uri) {
    case "file:///readme.md":
      return { contents: [{ uri, mimeType: "text/markdown", text: "hello" }] };
    case "file:///plain.txt":
      return { contents: [{ uri, text: "plain" }] };
    case "file:///bin.dat":
      return { contents: [{ uri, mimeType: "application/octet-stream", blob: "aGk=" }] };
    case "file:///big.txt":
      return { contents: [{ uri, mimeType: "text/plain", text: "x".repeat(70_000) }] };
    case "file:///empty":
      return { contents: [] };
    default:
      return { error: { code: -32602, message: `unknown resource: ${uri}` } };
  }
}

function callTool(params) {
  const name = params?.name;
  const args = params?.arguments ?? {};
  switch (name) {
    case "echo":
      return { result: { content: [{ type: "text", text: `echo:${String(args.msg ?? "")}` }] } };
    case "boom":
      return { error: { code: -32603, message: "tool exploded" } };
    case "content":
      return {
        result: {
          content: [
            { type: "text", text: "first" },
            { type: "text", text: "second" },
            { type: "image", data: "aGk=", mimeType: "image/png" },
            { type: "audio", data: "aGVsbG8=", mimeType: "audio/wav" },
            { type: "resource", resource: { uri: "file:///x", text: "res text" } },
            // 没有 text 的 resource：SDK 认 blob 形态，mcp.ts 才会走 `[resource: …]` 分支
            { type: "resource", resource: { uri: "file:///y", blob: "aGk=" } },
            { type: "resource_link", uri: "http://y", name: "Y" },
            { type: "resource_link", uri: "http://z", name: "Z" },
          ],
        },
      };
    case "error_result":
      return { result: { content: [{ type: "text", text: "bad" }], isError: true } };
    case "slow":
      // 永不回应：客户端只能靠超时收场
      return null;
    default:
      return { error: { code: -32602, message: `unknown tool: ${String(name)}` } };
  }
}

/** 处理一条 JSON-RPC 消息；返回要回的消息（通知回 null，`slow` 也回 null）。 */
function handleMessage(message) {
  if (message.method === undefined || message.id === undefined) return null;
  const { id, method, params } = message;
  const respond = (result) => ({ jsonrpc: "2.0", id, result });
  const fail = (code, text) => ({ jsonrpc: "2.0", id, error: { code, message: text } });
  switch (method) {
    case "initialize":
      return respond({
        protocolVersion: PROTOCOL_VERSION,
        capabilities: { tools: {}, resources: {} },
        serverInfo: { name: "fake-mcp", version: "1.0.0" },
      });
    case "ping":
      return respond({});
    case "tools/list":
      return respond({ tools: TOOLS });
    case "tools/call": {
      const outcome = callTool(params);
      if (outcome === null) return null;
      if (outcome.error) return { jsonrpc: "2.0", id, error: outcome.error };
      return respond(outcome.result);
    }
    case "resources/list": {
      const cursor = params?.cursor;
      if (cursor === undefined) return respond(RESOURCES_PAGE_1);
      if (cursor === "page2") return respond(RESOURCES_PAGE_2);
      return respond({ resources: [] });
    }
    case "resources/read": {
      const outcome = readResource(params?.uri);
      if (outcome.error) return { jsonrpc: "2.0", id, error: outcome.error };
      return respond(outcome);
    }
    default:
      return fail(-32601, "Method not found");
  }
}

function countHandled() {
  handled += 1;
  if (EXIT_AFTER > 0 && handled >= EXIT_AFTER) {
    // 立刻退出：客户端会看到连接断开
    setTimeout(() => process.exit(0), 0);
  }
}

// ---------------------------------------------------------------------------
// stdio
// ---------------------------------------------------------------------------

function startStdio() {
  let buffer = "";
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    buffer += chunk;
    let index = buffer.indexOf("\n");
    while (index !== -1) {
      const line = buffer.slice(0, index).replace(/\r$/, "");
      buffer = buffer.slice(index + 1);
      if (line.trim()) {
        let message;
        try {
          message = JSON.parse(line);
        } catch {
          message = null;
        }
        if (message) {
          log({ dir: "c2s", transport: "stdio", message });
          const response = handleMessage(message);
          if (response) process.stdout.write(`${JSON.stringify(response)}\n`);
          countHandled();
        }
      }
      index = buffer.indexOf("\n");
    }
  });
  process.stdin.on("end", () => process.exit(0));
}

// ---------------------------------------------------------------------------
// HTTP（Streamable HTTP 与旧版 SSE 共用一个 http 服务）
// ---------------------------------------------------------------------------

function readBody(request) {
  return new Promise((resolve) => {
    let raw = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      raw += chunk;
    });
    request.on("end", () => resolve(raw));
  });
}

function sendJson(response, status, payload, extraHeaders = {}) {
  const body = payload === undefined ? "" : JSON.stringify(payload);
  response.writeHead(status, {
    "content-type": "application/json",
    "content-length": Buffer.byteLength(body),
    ...extraHeaders,
  });
  response.end(body);
}

function sendSse(response, messages) {
  response.writeHead(200, {
    "content-type": "text/event-stream",
    "cache-control": "no-cache",
    connection: "keep-alive",
  });
  for (const message of messages) {
    response.write(`event: message\ndata: ${JSON.stringify(message)}\n\n`);
  }
  response.end();
}

function startHttp(kind) {
  /** 旧版 SSE：所有响应都从 GET 流推出去 */
  const sseClients = new Set();

  const server = createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", "http://127.0.0.1");
    const path = url.pathname;

    if (kind === "sse" && path === "/sse" && request.method === "GET") {
      log({ dir: "http", transport: "sse", method: "GET", path, headers: logHeaders(request.headers), status: 200 });
      response.writeHead(200, {
        "content-type": "text/event-stream",
        "cache-control": "no-cache",
        connection: "keep-alive",
      });
      response.write("event: endpoint\ndata: /messages\n\n");
      sseClients.add(response);
      request.on("close", () => sseClients.delete(response));
      return;
    }

    if (request.method !== "POST") {
      // Streamable HTTP 客户端在 `notifications/initialized` 之后会并发开一条 GET SSE 流：
      // 它的到达时机与后续 POST 之间的先后不稳定，所以**不记日志**（405 本身是正常情况）。
      response.writeHead(405, { "content-type": "text/plain" });
      response.end("Method Not Allowed");
      return;
    }

    const raw = await readBody(request);
    let payload = null;
    try {
      payload = raw ? JSON.parse(raw) : null;
    } catch {
      payload = null;
    }
    const messages = Array.isArray(payload) ? payload : payload ? [payload] : [];
    for (const message of messages) {
      log({
        dir: "c2s",
        transport: kind,
        method: "POST",
        path,
        headers: logHeaders(request.headers),
        message,
      });
    }

    if (UNAUTHORIZED) {
      log({ dir: "http", transport: kind, method: "POST", path, status: 401 });
      sendJson(response, 401, { error: "unauthorized" });
      return;
    }

    const responses = [];
    for (const message of messages) {
      const outcome = handleMessage(message);
      if (outcome) responses.push(outcome);
      countHandled();
    }

    if (responses.length === 0) {
      log({ dir: "http", transport: kind, method: "POST", path, status: 202 });
      response.writeHead(202);
      response.end();
      return;
    }

    const isInitialize = messages.some((message) => message.method === "initialize");
    const extra = isInitialize ? { "mcp-session-id": "fake-session" } : {};

    if (kind === "sse") {
      log({ dir: "http", transport: kind, method: "POST", path, status: 202 });
      response.writeHead(202);
      response.end();
      for (const client of sseClients) {
        for (const message of responses) {
          client.write(`event: message\ndata: ${JSON.stringify(message)}\n\n`);
        }
      }
      return;
    }

    if (RESPONSE_MODE === "sse") {
      log({ dir: "http", transport: kind, method: "POST", path, status: 200, mode: "sse" });
      response.writeHead(200, {
        "content-type": "text/event-stream",
        "cache-control": "no-cache",
        ...extra,
      });
      for (const message of responses) {
        response.write(`event: message\ndata: ${JSON.stringify(message)}\n\n`);
      }
      response.end();
      return;
    }

    log({ dir: "http", transport: kind, method: "POST", path, status: 200, mode: "json" });
    sendJson(response, 200, responses.length === 1 ? responses[0] : responses, extra);
  });

  server.listen(port, "127.0.0.1", () => {
    const address = server.address();
    process.stdout.write(`${JSON.stringify({ port: address.port })}\n`);
  });
}

if (mode === "stdio") startStdio();
else if (mode === "http") startHttp("http");
else if (mode === "sse") startHttp("sse");
else {
  process.stderr.write(`unknown mode: ${mode}\n`);
  process.exit(1);
}
