#!/usr/bin/env node
/**
 * MCP 客户端的契约 fixtures（`meowcode-rs/fixtures/mcp/`）。
 *
 *   node scripts/rust-mcp-contract.mjs record            全量重录（纯函数 + 传输）
 *   node scripts/rust-mcp-contract.mjs record <filter>   只录名字匹配的几条
 *   node scripts/rust-mcp-contract.mjs check             用当前 dist 重跑并与已录制逐字节比对
 *
 * 零真实网络：传输档连的是 `meowcode-rs/fixtures/mcp/fake-mcp-server.mjs`（127.0.0.1）。
 * Node 与 Rust 连的是同一份假服务器脚本，所以两边的 `statuses()` / 工具定义 / `callTool` /
 * `listResources` / `readResource` / 超时 / 断连可以直接逐字节比。
 *
 * 每个传输用例录成 `node/<name>.json`，键序固定：
 *
 *   { statuses: [快照…], tools: [{name, readOnly, definition}] | null,
 *     calls: {...} | null, resources: {...} | null, wire: [线路日志…] }
 *
 * 线路日志来自假服务器（`FAKE_MCP_LOG`）：收到哪些 JSON-RPC 消息、HTTP 用了哪些头。
 * 只记 `accept` / `content-type` / `mcp-session-id` / `mcp-protocol-version` / `authorization` /
 * `last-event-id`，因为 undici 与 reqwest 各自还会带 `accept-encoding` / `user-agent` / `host`。
 *
 * 落盘路径（`.meowcode/tool-output/…`）带时间戳与随机后缀，统一归一成 `<saved>`。
 */
import { spawn } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "mcp");
const pureDir = path.join(fixturesDir, "pure");
const nodeDir = path.join(fixturesDir, "node");
const fakeServerPath = path.join(fixturesDir, "fake-mcp-server.mjs");
const mcpModulePath = path.join(repoRoot, "dist", "plugins", "mcp.js");

const mcp = await import(pathToFileURL(mcpModulePath).href);
const {
  McpManager,
  createStdioOrHttpClient,
  expandEnvTemplates,
  isUnauthorizedError,
  mcpContentToResult,
  readMcpConfig,
  sanitizeMcpSchema,
  toToolDefinition,
  unresolvedEnvVars,
} = mcp;

/** Node 侧固定的重连退避（默认 1s/4s/16s 会把断连用例拖到 20 秒以上）。 */
const FAST_RECONNECT_DELAYS = [10, 10, 10];

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

const tempDirs = [];

async function makeTempRoot() {
  const dir = await mkdtemp(path.join(os.tmpdir(), "meow-mcp-contract-"));
  tempDirs.push(dir);
  return dir;
}

async function cleanupTempDirs() {
  await Promise.all(tempDirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
}

/** 落盘路径归一：`…/.meowcode/tool-output/mcp-<server>-<stamp>-<uuid>.log` → `<saved>`。 */
function normalizeOutput(text) {
  return String(text).replace(/\.meowcode[\\/]tool-output[\\/][^\s)]+/g, ".meowcode/tool-output/<saved>");
}

function normalizeValue(value) {
  if (typeof value === "string") return normalizeOutput(value);
  if (Array.isArray(value)) return value.map(normalizeValue);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = normalizeValue(item);
    return out;
  }
  return value;
}

async function withEnv(pairs, run) {
  const previous = new Map();
  for (const [key, value] of Object.entries(pairs)) {
    previous.set(key, process.env[key]);
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
  try {
    return await run();
  } finally {
    for (const [key, value] of previous) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  }
}

/** 起一台假服务器；http / sse 会等到端口打印出来。 */
async function startFakeServer(mode, env) {
  const child = spawn(process.execPath, [fakeServerPath, mode, "--port=0"], {
    env: { ...process.env, ...env },
    stdio: ["pipe", "pipe", "inherit"],
  });
  if (mode === "stdio") {
    return { child, port: null, stop: () => child.kill() };
  }
  const port = await new Promise((resolve, reject) => {
    let buffer = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buffer += chunk;
      const index = buffer.indexOf("\n");
      if (index === -1) return;
      const line = buffer.slice(0, index);
      try {
        resolve(JSON.parse(line).port);
      } catch (error) {
        reject(error);
      }
    });
    child.on("error", reject);
    setTimeout(() => reject(new Error(`fake server (${mode}) did not report a port`)), 10_000);
  });
  return { child, port, stop: () => child.kill() };
}

async function readWireLog(file) {
  let raw;
  try {
    raw = await readFile(file, "utf8");
  } catch {
    return [];
  }
  return raw
    .split("\n")
    .filter((line) => line.trim())
    .map((line) => JSON.parse(line));
}

/** 工具目录的派生形状：Rust 侧用同一份输入算同样的 `toToolDefinition`。 */
function toolDefinitions(tools) {
  return tools.map((tool) => ({
    name: tool.name,
    readOnly: tool.annotations?.readOnlyHint === true,
    definition: toToolDefinition(
      `mcp__fake__${tool.name}`,
      tool.description ?? `(MCP tool fake/${tool.name})`,
      tool.inputSchema,
    ),
  }));
}

async function waitForStatus(manager, name, status, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (manager.statuses()[name]?.status === status) return manager.statuses();
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`server "${name}" never reached status ${status}: ${JSON.stringify(manager.statuses())}`);
}

/** 统一的录制结果形状（键序固定）。 */
function result({ statuses = [], tools = null, calls = null, resources = null, wire = [] }) {
  return {
    statuses,
    tools,
    calls: calls ? normalizeValue(calls) : null,
    resources: resources ? normalizeValue(resources) : null,
    wire,
  };
}

// ---------------------------------------------------------------------------
// 传输档用例
// ---------------------------------------------------------------------------

const stdioConfig = (log, extraEnv = {}) => ({
  command: process.execPath,
  args: [fakeServerPath, "stdio"],
  env: { FAKE_MCP_LOG: log, FAKE_MCP_WATCHDOG_MS: "20000", ...extraEnv },
});

async function managerScenario({ config, wireLog, workspace, statusesAfter = true }) {
  const manager = new McpManager();
  await manager.start({ fake: config });
  const statuses = [manager.statuses()];
  const calls = {
    echo: await manager.callTool("fake", "echo", { msg: "hi" }),
    boom: await manager.callTool("fake", "boom", {}),
    content: await manager.callTool("fake", "content", {}),
    error_result: await manager.callTool("fake", "error_result", {}),
    unknown_tool: await manager.callTool("fake", "nope", {}),
    ghost_server: await manager.callTool("ghost", "echo", {}),
  };
  const resources = {
    list: await manager.listResources("fake"),
    list_page2: await manager.listResources("fake", "page2"),
    list_unknown_cursor: await manager.listResources("fake", "zzz"),
    readme: await manager.readResource("fake", "file:///readme.md", workspace),
    plain: await manager.readResource("fake", "file:///plain.txt", workspace),
    bin: await manager.readResource("fake", "file:///bin.dat", workspace),
    big: await manager.readResource("fake", "file:///big.txt", workspace),
    empty: await manager.readResource("fake", "file:///empty", workspace),
    unknown: await manager.readResource("fake", "file:///nope", workspace),
    blank_uri: await manager.readResource("fake", "   ", workspace),
  };
  if (statusesAfter) statuses.push(manager.statuses());
  await manager.dispose();
  statuses.push(manager.statuses());
  return result({ statuses, calls, resources, wire: await readWireLog(wireLog) });
}

const scenarios = [
  {
    name: "stdio.manager",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const workspace = await makeTempRoot();
      return await managerScenario({
        config: stdioConfig(wireLog),
        wireLog,
        workspace,
      });
    },
  },
  {
    name: "stdio.client",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const client = await createStdioOrHttpClient(stdioConfig(wireLog), "fake");
      const { tools } = await client.listTools(undefined, { timeout: 10_000 });
      const echo = await client.callTool(
        { name: "echo", arguments: { msg: "direct" } },
        undefined,
        { timeout: 5_000 },
      );
      let slow;
      try {
        await client.callTool({ name: "slow", arguments: {} }, undefined, { timeout: 300 });
        slow = { error: null };
      } catch (error) {
        slow = { error: error instanceof Error ? error.message : String(error) };
      }
      await client.close();
      return result({
        statuses: [],
        tools: toolDefinitions(tools),
        calls: { echo, slow },
        wire: await readWireLog(wireLog),
      });
    },
  },
  {
    name: "stdio.unsupported-protocol",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const manager = new McpManager();
      await manager.start({ fake: stdioConfig(wireLog, { FAKE_MCP_PROTO: "1999-01-01" }) });
      const statuses = [manager.statuses()];
      await manager.dispose();
      return result({ statuses, wire: await readWireLog(wireLog) });
    },
  },
  {
    name: "stdio.disconnect",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const manager = new McpManager();
      manager.reconnectDelays = FAST_RECONNECT_DELAYS;
      await manager.start({ fake: stdioConfig(wireLog, { FAKE_MCP_EXIT_AFTER: "3" }) });
      const statuses = [manager.statuses()];
      statuses.push(await waitForStatus(manager, "fake", "failed"));
      await manager.dispose();
      return result({ statuses, wire: await readWireLog(wireLog) });
    },
  },
  {
    name: "stdio.missing-command",
    async run() {
      const manager = new McpManager();
      await manager.start({ fake: { enabled: true } });
      const statuses = [manager.statuses()];
      await manager.dispose();
      return result({ statuses, wire: [] });
    },
  },
  {
    name: "stdio.unconfigured",
    async run() {
      const manager = new McpManager();
      await withEnv({ MEOW_MCP_CONTRACT_TOKEN: undefined }, async () => {
        await manager.start({
          fake: {
            url: "http://127.0.0.1:1/mcp",
            headers: { Authorization: "Bearer ${MEOW_MCP_CONTRACT_TOKEN}" },
          },
        });
      });
      const statuses = [manager.statuses()];
      await manager.dispose();
      return result({ statuses, wire: [] });
    },
  },
  {
    name: "stdio.restart",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const manager = new McpManager();
      const config = stdioConfig(wireLog);
      await manager.start({ fake: config });
      const statuses = [manager.statuses()];
      // 配置没变：不该重连（线路日志不增长）
      await manager.restart({ fake: config });
      statuses.push(manager.statuses());
      // 配置变了：拆掉重连
      await manager.restart({
        fake: { ...config, args: [fakeServerPath, "stdio", "--unused"] },
      });
      statuses.push(manager.statuses());
      await manager.dispose();
      statuses.push(manager.statuses());
      return result({ statuses, wire: await readWireLog(wireLog) });
    },
  },
  {
    name: "http.json",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const workspace = await makeTempRoot();
      const server = await startFakeServer("http", {
        FAKE_MCP_LOG: wireLog,
        FAKE_MCP_MODE: "json",
        FAKE_MCP_WATCHDOG_MS: "20000",
      });
      try {
        return await managerScenario({
          config: { url: `http://127.0.0.1:${server.port}/mcp` },
          wireLog,
          workspace,
        });
      } finally {
        server.stop();
      }
    },
  },
  {
    name: "http.sse",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const workspace = await makeTempRoot();
      const server = await startFakeServer("http", {
        FAKE_MCP_LOG: wireLog,
        FAKE_MCP_MODE: "sse",
        FAKE_MCP_WATCHDOG_MS: "20000",
      });
      try {
        return await managerScenario({
          config: { url: `http://127.0.0.1:${server.port}/mcp` },
          wireLog,
          workspace,
        });
      } finally {
        server.stop();
      }
    },
  },
  {
    name: "http.unauthorized",
    async run() {
      const root = await makeTempRoot();
      const wireLog = path.join(root, "wire.jsonl");
      const server = await startFakeServer("http", {
        FAKE_MCP_LOG: wireLog,
        FAKE_MCP_UNAUTHORIZED: "1",
        FAKE_MCP_WATCHDOG_MS: "20000",
      });
      try {
        const manager = new McpManager();
        await manager.start({ fake: { url: `http://127.0.0.1:${server.port}/mcp` } });
        const statuses = [manager.statuses()];
        await manager.dispose();
        return result({ statuses, wire: await readWireLog(wireLog) });
      } finally {
        server.stop();
      }
    },
  },
];

// ---------------------------------------------------------------------------
// 纯函数档用例
// ---------------------------------------------------------------------------

const PURE_ENV = {
  MEOW_MCP_SET: "value",
  MEOW_MCP_EMPTY: "",
};

const pureCases = {
  "env-expand": () =>
    [
      { input: "plain", output: "plain" },
      { input: "a-${MEOW_MCP_SET}-b", output: "a-value-b" },
      { input: "x-${MEOW_MCP_MISSING}-y", output: "x--y" },
      { input: "${MEOW_MCP_EMPTY}!", output: "!" },
      { input: "${MEOW_MCP_SET}${MEOW_MCP_SET}", output: "valuevalue" },
      { input: "${1A}", output: "${1A}" },
      { input: "${A-B}", output: "${A-B}" },
      { input: "${}", output: "${}" },
      { input: "$MEOW_MCP_SET", output: "$MEOW_MCP_SET" },
      { input: "${_${MEOW_MCP_SET}}", output: "${_value}" },
      { input: "中文-${MEOW_MCP_SET}-🐱", output: "中文-value-🐱" },
      { input: "${MEOW_MCP_SET", output: "${MEOW_MCP_SET" },
    ].map((item) => ({ ...item, env: PURE_ENV })),

  "env-unresolved": () =>
    [
      { config: {}, output: [] },
      { config: { command: "${MEOW_MCP_SET}" }, output: [] },
      { config: { command: "${MEOW_MCP_MISSING}" }, output: ["MEOW_MCP_MISSING"] },
      { config: { args: ["-y", "pkg@${MEOW_MCP_MISSING}"] }, output: ["MEOW_MCP_MISSING"] },
      { config: { url: "https://x/${MEOW_MCP_MISSING}/${MEOW_MCP_SET}" }, output: ["MEOW_MCP_MISSING"] },
      { config: { headers: { A: "Bearer ${MEOW_MCP_EMPTY}" } }, output: ["MEOW_MCP_EMPTY"] },
      { config: { env: { K: "${MEOW_MCP_MISSING}" } }, output: ["MEOW_MCP_MISSING"] },
      {
        config: {
          command: "${A}",
          args: ["${B}", "${A}"],
          url: "${C}",
          headers: { H: "${D}" },
          env: { E: "${B}" },
        },
        output: ["A", "B", "C", "D"],
      },
    ].map((item) => ({ ...item, env: PURE_ENV })),

  "text-clip": () => [
    { text: "  hello  ", max: 240, output: "hello" },
    { text: "a\r\nb\r\n\r\n\r\nc", max: 240, output: "a\nb\n\nc" },
    { text: "Short. Enough.", max: 240, output: "Short. Enough." },
    {
      text: [
        "Create an issue in the tracker with a title and body.",
        "This paragraph is pure marketing filler about how great the product is and how much time it saves teams.",
        "Use this when you need to file a bug or a feature request from the agent.",
        "Another long paragraph that should not survive the budget at all because it is just noise.",
      ].join(" "),
      max: 240,
      output: null,
    },
    { text: "word ".repeat(200), max: 40, output: null },
    { text: "第一句。第二句。第三句。", max: 8, output: null },
    { text: "用于查询天气。", max: 6, output: null },
    { text: `${"汉".repeat(120)}🐱🐱`, max: 120, output: null },
    { text: "one\n\ntwo\n\nthree", max: 12, output: null },
    { text: "Trigger on push. ".repeat(20), max: 60, output: null },
    { text: "", max: 10, output: "" },
  ],

  "schema-sanitize": () => [
    { node: null, depth: 0, output: null },
    { node: "x", depth: 0, output: "x" },
    { node: [1, 2], depth: 0, output: [1, 2] },
    { node: { type: "string" }, depth: 3, output: { type: "string" } },
    { node: { description: "no type" }, depth: 3, output: {} },
    {
      node: {
        type: "object",
        $schema: "https://json-schema.org/draft/2020-12/schema",
        $id: "x",
        $comment: "c",
        examples: [1],
        example: 2,
        deprecated: true,
        title: "T",
        description: "A description that is quite long. ".repeat(10),
        additionalProperties: false,
        additionalPropertiesObject: { type: "string" },
        properties: { a: { type: "string" } },
        items: { type: "string" },
        not: { type: "null" },
        anyOf: [{ type: "string" }],
        oneOf: [{ type: "number" }],
        allOf: [{ type: "boolean" }],
        $defs: { d: { type: "string" } },
        definitions: { e: { type: "number" } },
        enum: ["a"],
        const: 1,
        format: "date",
        pattern: "^a$",
        minimum: 1,
        maximum: 2,
        default: 3,
        required: ["a"],
      },
      depth: 0,
      output: null,
    },
    {
      node: {
        type: "object",
        properties: {
          a: {
            type: "object",
            properties: {
              b: {
                type: "object",
                properties: {
                  c: {
                    type: "object",
                    properties: { d: { type: "string", description: "too deep" } },
                  },
                },
              },
            },
          },
        },
      },
      depth: 0,
      output: null,
    },
    { node: { properties: { a: { title: "no description" } } }, depth: 0, output: null },
    { node: { properties: [1, 2] }, depth: 0, output: null },
    { node: { items: [{ type: "string" }] }, depth: 0, output: null },
  ],

  "tool-definition": () => [
    { name: "n", description: "d", schema: undefined, output: null },
    { name: "n", description: "d", schema: null, output: null },
    { name: "n", description: "d", schema: { type: "string" }, output: null },
    { name: "n", description: "d", schema: { properties: {} }, output: null },
    { name: "n", description: "d", schema: { properties: { a: { type: "string" } } }, output: null },
    {
      name: "n",
      description: "d",
      schema: { properties: { a: { type: "string" } }, required: ["a", 1, null] },
      output: null,
    },
    { name: "n", description: "d", schema: { properties: { a: { type: "string" } }, required: [1] }, output: null },
    { name: "n", description: "x".repeat(5000), schema: undefined, output: null },
    {
      name: "mcp__x__deep",
      description: "d",
      schema: {
        type: "object",
        properties: {
          a: {
            type: "object",
            properties: {
              b: { type: "object", properties: { c: { type: "object", properties: { d: { type: "string" } } } } },
            },
          },
        },
      },
      output: null,
    },
  ],

  "content-result": () => [
    { result: {}, output: null },
    { result: { content: [] }, output: null },
    { result: { content: [{ type: "text", text: "a" }, { type: "text", text: "b" }] }, output: null },
    { result: { content: [{ type: "text", text: "" }] }, output: null },
    { result: { content: [{ type: "text", text: "e" }], isError: true }, output: null },
    { result: { content: [{ type: "text", text: "e" }], isError: "true" }, output: null },
    { result: { content: [{ type: "image", data: "aGk=", mimeType: "image/png" }] }, output: null },
    { result: { content: [{ type: "image", data: "aGk=" }] }, output: null },
    { result: { content: [{ type: "audio", data: "aGVsbG8=", mimeType: "audio/wav" }] }, output: null },
    { result: { content: [{ type: "resource", resource: { uri: "file:///x", text: "res" } }] }, output: null },
    { result: { content: [{ type: "resource", resource: { uri: "file:///y" } }] }, output: null },
    { result: { content: [{ type: "resource", resource: {} }] }, output: null },
    { result: { content: [{ type: "resource_link", uri: "http://y", name: "Y" }] }, output: null },
    { result: { content: [{ type: "resource_link", uri: "http://z" }] }, output: null },
    { result: { content: [{ type: "resource_link", uri: "http://z", name: "" }] }, output: null },
    { result: { content: [{ type: "weird" }] }, output: null },
    { result: { content: [{ type: "" }] }, output: null },
    { result: { content: [{ type: "text", text: 5 }] }, output: null },
    { result: { content: "not-an-array" }, output: null },
  ],

  unauthorized: () => {
    const build = (probe) => {
      if (probe.kind === "error") {
        const Holder = { [probe.constructor]: class extends Error {} };
        const error = new Holder[probe.constructor](probe.message ?? "");
        if ("code" in probe) error.code = probe.code;
        return error;
      }
      return probe.value;
    };
    const probes = [
      { kind: "error", constructor: "UnauthorizedError", message: "nope" },
      { kind: "error", constructor: "StreamableHTTPError", message: "Error POSTing", code: 401 },
      { kind: "error", constructor: "Error", message: "server said 401" },
      { kind: "error", constructor: "Error", message: "Unauthorized" },
      { kind: "error", constructor: "Error", message: "unauthorized: token" },
      { kind: "error", constructor: "Error", message: "forbidden 4011" },
      { kind: "error", constructor: "McpError", message: "MCP error -32001: Request timed out", code: -32001 },
      { kind: "error", constructor: "Error", message: "boom", code: 403 },
      { kind: "error", constructor: "Error", message: "boom", code: "401" },
      { kind: "value", value: null },
      { kind: "value", value: undefined },
      { kind: "value", value: 0 },
      { kind: "value", value: "" },
      { kind: "value", value: false },
      { kind: "value", value: 401 },
      { kind: "value", value: "UnauthorizedError" },
      { kind: "value", value: "401" },
      { kind: "value", value: { code: 401 } },
      { kind: "value", value: { a: 1 } },
      { kind: "value", value: [401] },
    ];
    return probes.map((probe) => ({ probe, result: isUnauthorizedError(build(probe)) }));
  },
};

/** 纯函数用例里需要真文件的：`readMcpConfig` 多根合并。 */
const configReadCases = [
  {
    name: "user-only",
    home: { ".meowcode/mcp.json": JSON.stringify({ mcpServers: { a: { command: "a" } } }) },
    workspace: {},
  },
  {
    name: "project-overrides-user",
    home: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { shared: { command: "user" }, userOnly: { command: "user-only" } },
      }),
    },
    workspace: {
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { shared: { url: "http://x/${VAR}" } } }),
    },
  },
  {
    name: "no-mcp-servers-key",
    home: { ".meowcode/mcp.json": JSON.stringify({ broken: true }) },
    workspace: { ".meowcode/mcp.json": JSON.stringify({ mcpServers: null }) },
  },
  {
    name: "broken-json-is-reported",
    home: { ".meowcode/mcp.json": "{ not json" },
    workspace: { ".meowcode/mcp.json": JSON.stringify({ mcpServers: { ok: { command: "ok" } } }) },
  },
  {
    name: "jsonc-is-not-tolerated",
    home: { ".meowcode/mcp.json": '{\n  // comment\n  "mcpServers": {}\n}' },
    workspace: {},
  },
  {
    name: "trailing-comma-is-not-tolerated",
    home: {},
    workspace: { ".meowcode/mcp.json": '{ "mcpServers": { "a": { "command": "x" }, } }' },
  },
  {
    name: "non-object-entries-are-skipped",
    home: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { good: { command: "g" }, bad: null, worse: 5, list: [] },
      }),
    },
    workspace: {},
  },
  {
    name: "mcp-servers-array",
    home: { ".meowcode/mcp.json": JSON.stringify({ mcpServers: [{ command: "zero" }] }) },
    workspace: {},
  },
  {
    name: "missing-files",
    home: {},
    workspace: {},
  },
];

async function recordConfigRead() {
  const cases = [];
  for (const item of configReadCases) {
    const root = await makeTempRoot();
    const home = path.join(root, "home");
    const workspace = path.join(root, "workspace");
    for (const [base, files] of [
      [home, item.home],
      [workspace, item.workspace],
    ]) {
      for (const [relative, content] of Object.entries(files)) {
        const file = path.join(base, ...relative.split("/"));
        await mkdir(path.dirname(file), { recursive: true });
        await writeFile(file, content, "utf8");
      }
    }
    const read = await readMcpConfig({ workspace, homeDir: home });
    const errors = read.errors.map((error) => error.split(root).join("<root>"));
    cases.push({
      name: item.name,
      home: item.home,
      workspace: item.workspace,
      servers: read.servers,
      errors,
      // V8 的 JSON.parse 报错文案不复刻：Rust 只保证前缀与条数
      errorsPortable: errors.map((error) =>
        error.replace(/: invalid JSON \(.*\)$/, ": invalid JSON (<json-error>)"),
      ),
    });
  }
  return cases;
}

async function evaluatePure(name) {
  if (name === "config-read") return await recordConfigRead();
  const cases = pureCases[name]();
  return await withEnv(PURE_ENV, async () => {
    switch (name) {
      case "env-expand":
        return cases.map((item) => ({
          input: item.input,
          env: item.env,
          output: expandEnvTemplates(item.input),
        }));
      case "env-unresolved":
        return cases.map((item) => ({
          config: item.config,
          env: item.env,
          output: unresolvedEnvVars(item.config),
        }));
      case "text-clip":
        return cases.map((item) => ({
          text: item.text,
          max: item.max,
          output: clip(item.text, item.max),
        }));
      case "schema-sanitize":
        return cases.map((item) => ({
          node: item.node,
          depth: item.depth,
          output: sanitizeMcpSchema(item.node, item.depth),
        }));
      case "tool-definition":
        return cases.map((item) => ({
          name: item.name,
          description: item.description,
          schema: item.schema ?? null,
          output: toToolDefinition(item.name, item.description, item.schema),
        }));
      case "content-result":
        return cases.map((item) => ({
          result: item.result,
          output: mcpContentToResult(item.result),
        }));
      case "unauthorized":
        return cases;
      default:
        throw new Error(`unknown pure case set: ${name}`);
    }
  });
}

/** `clipMcpText` 不在 mcp.js 的导出里？导出列表见 src/plugins/mcp.ts。 */
function clip(text, max) {
  if (typeof mcp.clipMcpText !== "function") {
    throw new Error("dist/plugins/mcp.js does not export clipMcpText");
  }
  return mcp.clipMcpText(text, max);
}

const PURE_NAMES = [
  "env-expand",
  "env-unresolved",
  "config-read",
  "text-clip",
  "schema-sanitize",
  "tool-definition",
  "content-result",
  "unauthorized",
];

// ---------------------------------------------------------------------------
// 录制 / 校验
// ---------------------------------------------------------------------------

async function writeFixture(dir, name, value) {
  await mkdir(dir, { recursive: true });
  await writeFile(path.join(dir, `${name}.json`), JSON.stringify(value), "utf8");
}

async function readFixture(dir, name) {
  return await readFile(path.join(dir, `${name}.json`), "utf8");
}

async function record(filter) {
  const recorded = [];
  for (const name of PURE_NAMES) {
    if (filter && !name.includes(filter)) continue;
    const cases = await evaluatePure(name);
    await writeFixture(pureDir, name, cases);
    recorded.push(`pure/${name} (${cases.length} cases)`);
  }
  for (const scenario of scenarios) {
    if (filter && !scenario.name.includes(filter)) continue;
    const value = await scenario.run();
    await writeFixture(nodeDir, scenario.name, value);
    recorded.push(`node/${scenario.name}`);
  }
  await writeFixture(
    fixturesDir,
    "cases",
    {
      pure: PURE_NAMES,
      node: scenarios.map((scenario) => scenario.name),
      note: "Node 录制与 Rust 契约测试连同一份 fake-mcp-server.mjs；零真实网络。",
    },
  );
  console.log(`recorded:\n  ${recorded.join("\n  ")}`);
}

async function check() {
  const problems = [];
  for (const name of PURE_NAMES) {
    const actual = JSON.stringify(await evaluatePure(name));
    const expected = await readFixture(pureDir, name);
    if (actual !== expected) problems.push(`pure/${name}.json drifted`);
  }
  for (const scenario of scenarios) {
    const actual = JSON.stringify(await scenario.run());
    const expected = await readFixture(nodeDir, scenario.name);
    if (actual !== expected) problems.push(`node/${scenario.name}.json drifted`);
  }
  if (problems.length) {
    throw new Error(`MCP contract fixtures drifted:\n  ${problems.join("\n  ")}`);
  }
  console.log("MCP contract fixtures match the current dist byte for byte");
}

const command = process.argv[2];
const filter = process.argv[3];
try {
  if (command === "record") await record(filter);
  else if (command === "check") await check();
  else {
    console.error("usage: node scripts/rust-mcp-contract.mjs <record|check> [name-filter]");
    process.exitCode = 1;
  }
} finally {
  await cleanupTempDirs();
}
