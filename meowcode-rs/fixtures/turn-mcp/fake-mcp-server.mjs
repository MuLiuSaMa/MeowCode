#!/usr/bin/env node
/**
 * turn-mcp 用例的假 MCP server（stdio JSON-RPC）。
 *
 * 只服务 `fixtures/turn-mcp/` 的回合录制：Node 的真实 `McpManager` 与 Rust 的
 * `meow_mcp::McpManager` 连的是同一份脚本，工具定义与回执因此可以逐字节比。
 *
 * 工具刻意分成两类：
 * - `echo`：没有 `annotations`，按「有副作用、串行」处理（`mcp.ts:840-841`）。
 *   回合用例用它，避开 Node 的 midstream 提前执行（`runtime.ts:5726`）——
 *   那条路径只对 `readOnlyHint === true` 的工具生效，事件顺序与 Rust 的批调度不同。
 * - `read_note`：`readOnlyHint: true`，给契约断言 `readOnly → parallelSafe` 用。
 *
 * 不声明 `resources` 能力：资源工具（`mcp__<server>__list_resources` / `read_resource`）
 * 属于 `meow-mcp` 的传输契约，不在这条回合里重复。
 *
 * 环境变量 `FAKE_TURN_MCP_WATCHDOG_MS`：兜底自杀时间，避免录制失败留下子进程。
 */
const PROTOCOL_VERSION = process.env.FAKE_TURN_MCP_PROTO ?? "2025-06-18";
const WATCHDOG_MS = Number(process.env.FAKE_TURN_MCP_WATCHDOG_MS ?? "60000");

if (WATCHDOG_MS > 0) {
  setTimeout(() => process.exit(0), WATCHDOG_MS).unref();
}

const TOOLS = [
  {
    name: "echo",
    description: "Echo a message back.",
    inputSchema: {
      type: "object",
      properties: { msg: { type: "string", description: "Message to echo." } },
      required: ["msg"],
    },
  },
  {
    name: "read_note",
    description: "Read a note by name.",
    inputSchema: {
      type: "object",
      properties: { name: { type: "string", description: "Note name." } },
      required: ["name"],
    },
    annotations: { readOnlyHint: true },
  },
];

function callTool(params) {
  const args = params?.arguments ?? {};
  switch (params?.name) {
    case "echo":
      return { content: [{ type: "text", text: `echo:${String(args.msg ?? "")}` }] };
    case "read_note":
      return { content: [{ type: "text", text: `note:${String(args.name ?? "")}` }] };
    default:
      return { error: { code: -32602, message: `unknown tool: ${String(params?.name)}` } };
  }
}

function handleMessage(message) {
  if (message.method === undefined || message.id === undefined) return null;
  const { id, method, params } = message;
  const respond = (result) => ({ jsonrpc: "2.0", id, result });
  const fail = (code, text) => ({ jsonrpc: "2.0", id, error: { code, message: text } });
  switch (method) {
    case "initialize":
      return respond({
        protocolVersion: PROTOCOL_VERSION,
        capabilities: { tools: {} },
        serverInfo: { name: "fake-turn-mcp", version: "1.0.0" },
      });
    case "ping":
      return respond({});
    case "tools/list":
      return respond({ tools: TOOLS });
    case "tools/call": {
      const outcome = callTool(params);
      if (outcome.error) return { jsonrpc: "2.0", id, error: outcome.error };
      return respond(outcome);
    }
    default:
      return fail(-32601, "Method not found");
  }
}

let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let index = buffer.indexOf("\n");
  while (index !== -1) {
    const line = buffer.slice(0, index).replace(/\r$/, "");
    buffer = buffer.slice(index + 1);
    if (line.trim()) {
      let message = null;
      try {
        message = JSON.parse(line);
      } catch {
        message = null;
      }
      if (message) {
        const response = handleMessage(message);
        if (response) process.stdout.write(`${JSON.stringify(response)}\n`);
      }
    }
    index = buffer.indexOf("\n");
  }
});
process.stdin.on("end", () => process.exit(0));
