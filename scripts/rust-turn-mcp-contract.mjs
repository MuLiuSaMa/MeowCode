#!/usr/bin/env node
/**
 * MCP 工具进回合的真实契约（`meowcode-rs/fixtures/turn-mcp/`）。
 *
 *   node scripts/rust-turn-mcp-contract.mjs record   起真实 `McpManager` + 真实 `AgentRuntime`，
 *                                                     回放模型流并录制
 *   node scripts/rust-turn-mcp-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 三个用例各钉一件事：
 * - `mcp-call`：`mcp__fake__echo` 已在会话里被提升为可见（模拟此前 `tool_search` 命中），
 *   模型调用它 → 工具执行 → 结果回模型 → 收尾。`events` / `frames` / `requests` 逐字节。
 * - `mcp-deferred`：**未**提升时 MCP 工具不进 `tools` 段；模型调 `tool_search` 命中后，
 *   下一次请求的 `tools` 段才多出 `mcp__fake__echo`（`src/agent/tools.ts:1232-1256`）。
 * - `mcp-disconnected`：`dispose()` 之后工具被摘掉、记进 retired，模型再调时拿到
 *   `Tool "…" is temporarily unavailable …`；manager 级的 `callTool` 回
 *   `MCP server "fake" is not connected.`（`src/plugins/mcp.ts:538`）。
 *
 * 假 server 是 `fixtures/turn-mcp/fake-mcp-server.mjs`（stdio，无网络）。
 * 确定性：`crypto.randomUUID` / `Date` 脚本化，`fetch` 桩回放每一轮的 SSE 分块。
 */
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "turn-mcp");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const FAKE_SERVER = path.join(fixturesDir, "fake-mcp-server.mjs");
const ROOT_PLACEHOLDER = "<root>";
const TRACE_ID = "trace-contract";
const PROVIDER = {
  id: "p",
  name: "P",
  protocol: "openai-chat-completions",
  baseUrl: "http://localhost/v1",
  apiKey: "contract-key",
  model: "m",
  contextWindow: 128000,
  maxTokens: 4096,
};

function sse(frames) {
  return frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
}

function textRound(chunks) {
  return chunks.map((chunk) => ({ choices: [{ delta: { role: "assistant", content: chunk } }] }));
}

function toolCallRound(id, name, args) {
  return [
    {
      choices: [
        {
          delta: {
            tool_calls: [
              {
                index: 0,
                id,
                type: "function",
                function: { name, arguments: JSON.stringify(args) },
              },
            ],
          },
        },
      ],
    },
  ];
}

function finalFrame(reason, usage) {
  return { choices: [{ delta: {}, finish_reason: reason }], ...(usage ? { usage } : {}) };
}

const cases = [
  {
    name: "mcp-call",
    kind: "turn",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["tool_search", "mcp__fake__echo"],
    promote: ["mcp__fake__echo"],
    prompt: "echo hello over mcp",
    workspaceFiles: {},
    tool: { id: "call_mcp", name: "mcp__fake__echo", args: { msg: "hello" } },
    rounds: [
      [
        ...toolCallRound("call_mcp", "mcp__fake__echo", { msg: "hello" }),
        finalFrame("tool_calls", { prompt_tokens: 90, completion_tokens: 14, total_tokens: 104 }),
      ],
      [
        ...textRound(["Done."]),
        finalFrame("stop", { prompt_tokens: 180, completion_tokens: 3, total_tokens: 183 }),
      ],
    ],
  },
  {
    name: "mcp-deferred",
    kind: "turn",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["tool_search", "mcp__fake__echo"],
    promote: [],
    prompt: "find the echo tool",
    workspaceFiles: {},
    tool: { id: "call_search", name: "tool_search", args: { query: "echo" } },
    rounds: [
      [
        ...toolCallRound("call_search", "tool_search", { query: "echo" }),
        finalFrame("tool_calls", { prompt_tokens: 90, completion_tokens: 12, total_tokens: 102 }),
      ],
      [
        ...textRound(["Found it."]),
        finalFrame("stop", { prompt_tokens: 190, completion_tokens: 3, total_tokens: 193 }),
      ],
    ],
  },
  {
    name: "mcp-disconnected",
    kind: "disconnected",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["tool_search", "mcp__fake__echo"],
    promote: ["mcp__fake__echo"],
    workspaceFiles: {},
  },
];

// ───────────────────────────── record-one ─────────────────────────────

async function recordOne(name) {
  const testCase = cases.find((entry) => entry.name === name);
  if (!testCase) throw new Error(`未知用例：${name}`);

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-turn-mcp-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  for (const [file, content] of Object.entries(testCase.workspaceFiles ?? {})) {
    await mkdir(path.dirname(path.join(workspace, file)), { recursive: true });
    await writeFile(path.join(workspace, file), content);
  }

  // ---- 真实 McpManager：先连好、注册完，再进脚本化时钟 ----
  const { McpManager } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "plugins", "mcp.js")).href
  );
  const manager = new McpManager();
  await manager.start(
    {
      fake: {
        command: process.execPath,
        args: [FAKE_SERVER],
        env: { FAKE_TURN_MCP_WATCHDOG_MS: "60000" },
        timeoutMs: 20000,
      },
    },
    () => undefined,
  );
  const statusesBefore = manager.statuses();

  // ---- 确定性 id / 时钟（MCP 连接本身不消耗它们）----
  const RealDate = Date;
  const uuidLog = [];
  let uuidCounter = 0;
  let atomicCounter = 0;
  crypto.randomUUID = () => {
    if ((new Error().stack ?? "").includes("atomic-json")) {
      return `a0000000-0000-4000-8000-${String(atomicCounter++).padStart(12, "0")}`;
    }
    const value = `${String(uuidCounter++).padStart(8, "0")}-0000-4000-8000-000000000000`;
    uuidLog.push(value);
    return value;
  };
  syncBuiltinESMExports();

  const BASE_MS = RealDate.parse("2026-01-01T00:00:00.000Z");
  const dateLog = [];
  const msLog = [];
  let clockIndex = 0;
  class ScriptedDate extends RealDate {
    constructor(...args) {
      if (args.length === 0) {
        const ms = BASE_MS + clockIndex++ * 1000;
        dateLog.push(new RealDate(ms).toISOString());
        super(ms);
      } else {
        super(...args);
      }
    }

    static now() {
      const value = BASE_MS + clockIndex * 1000;
      msLog.push(value);
      return value;
    }
  }
  globalThis.Date = ScriptedDate;

  const toolsModule = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "tools.js")).href
  );
  const { promoteDynamicTool, listDynamicToolDefinitions, executeTool } = toolsModule;
  for (const toolName of testCase.promote ?? []) promoteDynamicTool(toolName);

  let fixture;
  if (testCase.kind === "turn") {
    fixture = await recordTurn(testCase, { root, sessionsDir, workspace, uuidLog, dateLog, msLog });
  } else {
    const toolsBefore = listDynamicToolDefinitions();
    await manager.dispose();
    const statusesAfter = manager.statuses();
    const notConnected = await manager.callTool("fake", "echo", { msg: "hello" });
    const retired = await executeTool("mcp__fake__echo", { msg: "hello" }, workspace);
    const toolsAfter = listDynamicToolDefinitions();
    fixture = {
      name: testCase.name,
      traceId: TRACE_ID,
      platform: process.platform,
      mcp: { statusesBefore, statusesAfter, toolsBefore, toolsAfter, notConnected, retired },
    };
  }

  await manager.dispose().catch(() => undefined);
  await writeFixture(fixture, testCase, { root, uuidLog, dateLog, msLog });
  await rm(root, { recursive: true, force: true });
  process.exit(0);
}

async function recordTurn(testCase, ctx) {
  const { root, sessionsDir, workspace, uuidLog, dateLog, msLog } = ctx;
  // ---- fetch 桩：按用例回放每一轮的分块 ----
  const requests = [];
  let roundIndex = 0;
  globalThis.fetch = async (url, init) => {
    requests.push({ url: String(url), body: init?.body ? String(init.body) : "" });
    const frames = testCase.rounds[Math.min(roundIndex, testCase.rounds.length - 1)];
    roundIndex += 1;
    return new Response(sse(frames), {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  };

  const { AgentRuntime } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "runtime.js")).href
  );
  const runtime = new AgentRuntime({
    providers: [PROVIDER],
    sessionsDir,
    homeDir: root,
    workspace,
    systemPrompt: testCase.systemPrompt,
    systemSegments: [],
    injectInstructions: false,
    memory: false,
    distill: false,
    learning: false,
    snapshots: { enabled: false },
    enableTaskTool: false,
    allowedTools: testCase.tools,
  });

  await runtime.newSession(workspace);
  await runtime.current.appendTitle(testCase.title);

  const events = [];
  runtime.onEvent((event) => events.push(event));

  await runtime.prompt(testCase.prompt);
  await new Promise((resolve) => setTimeout(resolve, 50));

  const sessionFile = runtime.current.filePath;
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text.split(escapedRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  const sessionText = substitute(await readFile(sessionFile, "utf8"));

  const workspaceAfter = {};
  for (const file of await listFiles(workspace)) {
    workspaceAfter[file] = await readFile(path.join(workspace, file), "utf8");
  }

  const frames = events.map((event, index) => ({
    traceId: TRACE_ID,
    seq: index + 1,
    json: substitute(JSON.stringify({ ...event, traceId: TRACE_ID, seq: index + 1 })),
  }));

  await runtime.close?.().catch(() => undefined);

  return {
    name: testCase.name,
    traceId: TRACE_ID,
    platform: process.platform,
    events: events.map((event) => substitute(JSON.stringify(event))),
    frames,
    requests: requests.map((request) => ({
      url: substitute(request.url),
      body: substitute(request.body),
    })),
    sessionFile: sessionText,
    workspace: workspaceAfter,
    uuids: [...uuidLog],
    dates: [...dateLog],
    nowMs: [...msLog],
  };
}

async function writeFixture(fixture, testCase, ctx) {
  const { root, uuidLog, dateLog, msLog } = ctx;
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text.split(escapedRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  const final = {
    ...fixture,
    uuids: [...uuidLog],
    dates: [...dateLog],
    nowMs: [...msLog],
    consumed: { uuids: uuidLog.length, dates: dateLog.length, nowMs: msLog.length },
  };
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    path.join(nodeFixturesDir, `${testCase.name}.json`),
    `${substitute(JSON.stringify(final, null, 2))}\n`,
  );
}

async function listFiles(dir, prefix = "") {
  const found = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) found.push(...(await listFiles(path.join(dir, entry.name), relative)));
    else found.push(relative);
  }
  return found.sort();
}

// ───────────────────────────── 入口 ─────────────────────────────

const [command, argument] = process.argv.slice(2);

if (command === "record-one") {
  await recordOne(argument);
} else if (command === "record") {
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify({ provider: PROVIDER, cases }, null, 2)}\n`,
  );
  for (const testCase of cases) {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", testCase.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${testCase.name} 录制失败`);
    process.stdout.write(`recorded ${testCase.name}\n`);
  }
} else if (command === "check") {
  let mismatched = 0;
  for (const testCase of cases) {
    const target = path.join(nodeFixturesDir, `${testCase.name}.json`);
    let recorded;
    try {
      recorded = await readFile(target, "utf8");
    } catch {
      throw new Error(`缺少 ${target}，先跑 record`);
    }
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", testCase.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${testCase.name} 重跑失败`);
    const after = await readFile(target, "utf8");
    if (after !== recorded) {
      mismatched += 1;
      process.stdout.write(`mismatch: ${testCase.name}\n`);
    } else {
      process.stdout.write(`ok: ${testCase.name}\n`);
    }
  }
  if (mismatched > 0) throw new Error(`${mismatched} 个用例与录制不一致`);
} else {
  process.stderr.write("用法：node scripts/rust-turn-mcp-contract.mjs <record|check>\n");
  process.exit(2);
}
