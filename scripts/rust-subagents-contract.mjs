#!/usr/bin/env node
/**
 * 子 Agent 路由与相邻两条会话写路由的契约 fixtures（`meowcode-rs/fixtures/subagents/`）。
 *
 *   node scripts/rust-subagents-contract.mjs record   用真实 Node 服务端逐条跑，把状态码、
 *                                                    `content-type` / `cache-control`、响应体原文
 *                                                    与请求之后的 `sessions/**` 写进 `cases.json`
 *
 * 覆盖：
 *   GET  /session/subagents/:agentId/messages    只读子会话转录（磁盘 + `state.json`）
 *   POST /session/subagents/:agentId/abort       停止运行中的子 Agent（要活跃 runtime）
 *   POST /session/subagents/:agentId/prompt      续聊已结束的子 Agent（要活跃 runtime）
 *   POST /session/subagents/:agentId/steer       给运行中的子 Agent 插话（要活跃 runtime）
 *   POST /session/steer                          强制插话当前回合（要活跃回合 + 队列）
 *   POST /session/recovered/discard              丢弃重启后恢复出来的待发送消息（追加落盘）
 *
 * 前四条里只有 `messages` 完全由磁盘决定（`live` 恒为 false：录制时没有活跃子 Agent，
 * Rust 也没有可寻址的活跃子 Agent 注册表）。其余三条只录校验 / 错误分支：
 *  - `abort` 的有效 id 在 Node 里没有活跃子 Agent → 409 `not_running`；
 *  - `prompt` 只录「子会话缺失 / 已停止」这类磁盘可判定的失败，可续聊的分支会真的起回合
 *    （要 provider），不录；
 *  - `steer` 只录「队列里没有这一项」→ 409 `not_steerable`（Rust 的队列恒为空）。
 *
 * # 用例形状
 *
 * 每条用例一份全新的临时树。`seed` 是请求前的文件（相对临时根），`<root>` 是临时根
 * 占位符。`expect.bodyText` 是 `response.text()` 原文：比的是序列化后的字符串本身，
 * 键序是契约。`expect.tree` 是请求之后的 `sessions/**`。
 *
 * # 归一化（录制与 Rust 测试用同一套）
 *
 * - 临时根 → `<root>`（JSON 转义形态、正斜杠形态、原始形态都替换）；
 * - 路径分隔符：JSON 里的 `\\` 统一成正斜杠，fixture 在 Windows 录、别的平台回放也能比；
 * - `queued_prompt_removed` 的 `id` / `timestamp` 每次写都不同 → `<id>` / `<timestamp>`。
 *
 * # 时间与随机 id
 *
 * 会话恢复（Node 启动时 `recoverSession`）与 `state.json` 的 `updatedAt` 会写当前时间，
 * 条目 id 来自 `randomUUID()`。这里把 `Date`（无参构造 / `Date.now`）与
 * `crypto.randomUUID` 固定住，Node 的落盘才会逐字节可复现；否则 `state.json` 每录一次
 * 都不一样，Rust 侧（不重写 `state.json`）无从对齐。
 */
import crypto from "node:crypto";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "subagents");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "subagents-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const BASE_ISO = "2026-01-01T00:00:00.000Z";
const BASE_MS = Date.parse(BASE_ISO);

crypto.randomUUID = () => "00000000-0000-4000-8000-000000000000";
syncBuiltinESMExports();

// 冻结时间：`new Date().toISOString()` 与 `Date.now()` 都返回 BASE_ISO。
const RealDate = Date;
class FrozenDate extends RealDate {
  constructor(...args) {
    if (args.length === 0) super(BASE_MS);
    else super(...args);
  }
  static now() {
    return BASE_MS;
  }
}
globalThis.Date = FrozenDate;

const WORKSPACE = `${ROOT_PLACEHOLDER}/workspace`;
const PARENT_ID = "11111111-1111-4111-8111-111111111111";
const OTHER_PARENT_ID = "22222222-2222-4222-8222-222222222222";
const AGENT_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const OTHER_AGENT_ID = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const PARENT_FILE = `${ROOT_PLACEHOLDER}/sessions/parent.jsonl`;
const CHILD_DIR = `${ROOT_PLACEHOLDER}/sessions/subagents/${PARENT_ID}`;
const CHILD_FILE = `${CHILD_DIR}/${AGENT_ID}.jsonl`;

function sessionFile(id, entries = [], cwd = WORKSPACE) {
  const lines = [JSON.stringify({ type: "session", version: 2, id, cwd, createdAt: BASE_ISO })];
  for (const entry of entries) lines.push(JSON.stringify(entry));
  return `${lines.join("\n")}\n`;
}

function subagentFile(entries = [], header = {}) {
  const lines = [
    JSON.stringify({
      type: "session",
      version: 2,
      id: AGENT_ID,
      cwd: WORKSPACE,
      createdAt: BASE_ISO,
      agentKind: "subagent",
      parentSessionId: PARENT_ID,
      parentCallId: "call-1",
      description: "Trace the parser",
      agentType: "explore",
      ...header,
    }),
  ];
  for (const entry of entries) lines.push(JSON.stringify(entry));
  return `${lines.join("\n")}\n`;
}

const stateJson = (fields = {}) =>
  JSON.stringify({
    version: 1,
    lastSessionFile: PARENT_FILE,
    updatedAt: BASE_ISO,
    ...fields,
  });

const message = (id, parentId, role, content, extra = {}) => ({
  type: "message",
  id,
  parentId,
  timestamp: BASE_ISO,
  message: { role, content, ...extra },
});

const entry = (type, id, parentId, fields = {}) => ({
  type,
  id,
  parentId,
  timestamp: BASE_ISO,
  ...fields,
});

const titleEntry = (title) => entry("title", "t1", "m1", { title });
const turnStart = (turnId, id = "ts1") => entry("turn_start", id, "m2", { turnId });
const turnEnd = (turnId, status, error) =>
  entry("turn_end", "te1", "m2", { turnId, status, ...(error ? { error } : {}) });

const fullEntries = [
  titleEntry("Repo map"),
  message("m1", null, "user", "map the parser", {
    images: [{ data: "AAAA", mimeType: "image/png" }],
    documents: [],
  }),
  message("m2", "m1", "assistant", "looking", { images: [], documents: [] }),
  message("m3", "m2", "tool", "tool output", { tool_call_id: "call-2", name: "read_file" }),
  entry("compaction_started", "c1s", "m3", { compactionId: "c1", messageIndex: 3 }),
  entry("compaction_summary", "c1m", "c1s", { compactionId: "c1", summary: "early context" }),
  entry("compaction_end", "c1e", "c1m", { compactionId: "c1", status: "completed" }),
  turnStart("turn-1"),
  turnEnd("turn-1", "completed"),
  entry("usage", "u1", "te1", {
    source: "chat",
    roundId: "r1",
    inputTokens: 100,
    uncachedInputTokens: 60,
    outputTokens: 10,
    cacheReadTokens: 40,
    cacheWriteTokens: 5,
  }),
  entry("usage", "u2", "u1", {
    source: "chat",
    roundId: "r1",
    inputTokens: 120,
    uncachedInputTokens: 80,
    outputTokens: 12,
    cacheReadTokens: 40,
  }),
  entry("usage", "u3", "u2", {
    source: "title",
    inputTokens: 999,
    outputTokens: 999,
  }),
];

const queueEntries = [
  entry("queued_prompt", "q1e", "t1", { queueId: "q1", text: "one" }),
  entry("queued_prompt", "q2e", "q1e", { queueId: "q2", text: "two" }),
];

const removedEntries = [
  entry("queued_prompt", "q1e", "t1", { queueId: "q1", text: "one" }),
  entry("queued_prompt_removed", "q1r", "q1e", { queueId: "q1", reason: "user" }),
  entry("queued_prompt", "q2e", "q1r", { queueId: "q2", text: "two" }),
];

const deliveredEntries = [
  entry("queued_prompt", "q1e", "t1", { queueId: "q1", text: "one" }),
  entry("turn_start", "ts1", "q1e", { turnId: "turn-9", queueId: "q1", text: "one" }),
  entry("turn_end", "te1", "ts1", { turnId: "turn-9", status: "completed" }),
];

const stoppedParentEntries = [
  entry("subagent", "sa1", "t1", {
    agentId: AGENT_ID,
    callId: "call-1",
    description: "Trace the parser",
    agentType: "explore",
    status: "aborted",
    startedAt: BASE_ISO,
    endedAt: BASE_ISO,
    stoppedAt: BASE_ISO,
  }),
];

const workingSeed = (childEntries) => ({
  "sessions/state.json": stateJson(),
  "sessions/parent.jsonl": sessionFile(PARENT_ID),
  [`sessions/subagents/${PARENT_ID}/${AGENT_ID}.jsonl`]: subagentFile(childEntries),
});

const CASES = [
  {
    name: "messages.no-session",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {},
  },
  {
    name: "messages.invalid-agent-id",
    request: { method: "GET", path: "/session/subagents/not-a-uuid/messages" },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "messages.parent-not-uuid",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson({ lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/parent.jsonl` }),
      "sessions/parent.jsonl": sessionFile("parent-without-uuid"),
    },
  },
  {
    name: "messages.missing-transcript",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "messages.foreign-parent",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
      [`sessions/subagents/${OTHER_PARENT_ID}/${AGENT_ID}.jsonl`]: subagentFile([]),
    },
  },
  {
    name: "messages.header-kind",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
      [`sessions/subagents/${PARENT_ID}/${AGENT_ID}.jsonl`]: subagentFile([], {
        agentKind: "main",
      }),
    },
  },
  {
    name: "messages.header-parent",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
      [`sessions/subagents/${PARENT_ID}/${AGENT_ID}.jsonl`]: subagentFile([], {
        parentSessionId: OTHER_PARENT_ID,
      }),
    },
  },
  {
    name: "messages.header-id",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
      [`sessions/subagents/${PARENT_ID}/${AGENT_ID}.jsonl`]: subagentFile([], {
        id: OTHER_AGENT_ID,
      }),
    },
  },
  {
    name: "messages.invalid-transcript",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
      [`sessions/subagents/${PARENT_ID}/${AGENT_ID}.jsonl`]: '{"type":"message"}\n',
    },
  },
  {
    name: "messages.full-projection",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: workingSeed(fullEntries),
  },
  {
    name: "messages.open-turn",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: workingSeed([message("m1", null, "user", "map the parser"), turnStart("turn-1")]),
  },
  {
    name: "messages.last-turn-error",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: workingSeed([
      message("m1", null, "user", "map the parser"),
      turnEnd("turn-1", "error", "boom"),
    ]),
  },
  {
    name: "messages.last-turn-aborted",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: workingSeed([
      message("m1", null, "user", "map the parser"),
      turnEnd("turn-1", "aborted"),
    ]),
  },
  {
    name: "messages.no-turns",
    request: { method: "GET", path: `/session/subagents/${AGENT_ID}/messages` },
    seed: workingSeed([message("m1", null, "user", "map the parser")]),
  },
  {
    name: "abort.no-session",
    request: { method: "POST", path: `/session/subagents/${AGENT_ID}/abort`, body: {} },
    seed: {},
  },
  {
    name: "abort.invalid-agent-id",
    request: { method: "POST", path: "/session/subagents/not-a-uuid/abort", body: {} },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "abort.not-running",
    request: { method: "POST", path: `/session/subagents/${AGENT_ID}/abort`, body: {} },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "prompt.no-session",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_ID}/prompt`,
      body: { message: "continue" },
    },
    seed: {},
  },
  {
    name: "prompt.invalid-agent-id",
    request: {
      method: "POST",
      path: "/session/subagents/not-a-uuid/prompt",
      body: { message: "continue" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "prompt.empty-message",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_ID}/prompt`,
      body: { message: "   " },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "prompt.missing-transcript",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_ID}/prompt`,
      body: { message: "continue" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "prompt.stopped",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_ID}/prompt`,
      body: { message: "continue" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID, stoppedParentEntries),
      [`sessions/subagents/${PARENT_ID}/${AGENT_ID}.jsonl`]: subagentFile([
        message("m1", null, "user", "map the parser"),
      ]),
    },
  },
  {
    name: "steer.missing-id",
    request: { method: "POST", path: "/session/steer", body: {} },
    seed: {},
  },
  {
    name: "steer.empty-id",
    request: { method: "POST", path: "/session/steer", body: { id: "   " } },
    seed: {},
  },
  {
    name: "steer.bad-session-id",
    request: { method: "POST", path: "/session/steer", body: { id: "q1", sessionId: 5 } },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "steer.unknown-session",
    request: {
      method: "POST",
      path: "/session/steer",
      body: { id: "q1", sessionId: OTHER_AGENT_ID },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "steer.no-session",
    request: { method: "POST", path: "/session/steer", body: { id: "q1" } },
    seed: {},
  },
  {
    name: "steer.not-queued",
    request: { method: "POST", path: "/session/steer", body: { id: "q1" } },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID),
    },
  },
  {
    name: "discard.missing-id",
    request: { method: "POST", path: "/session/recovered/discard", body: {} },
    seed: {},
  },
  {
    name: "discard.no-session",
    request: {
      method: "POST",
      path: "/session/recovered/discard",
      body: { id: "q1" },
    },
    seed: {},
  },
  {
    name: "discard.success",
    request: {
      method: "POST",
      path: "/session/recovered/discard",
      body: { id: "q1" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID, queueEntries),
    },
  },
  {
    name: "discard.unknown",
    request: {
      method: "POST",
      path: "/session/recovered/discard",
      body: { id: "nope" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID, queueEntries),
    },
  },
  {
    name: "discard.already-removed",
    request: {
      method: "POST",
      path: "/session/recovered/discard",
      body: { id: "q1" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID, removedEntries),
    },
  },
  {
    name: "discard.delivered",
    request: {
      method: "POST",
      path: "/session/recovered/discard",
      body: { id: "q1" },
    },
    seed: {
      "sessions/state.json": stateJson(),
      "sessions/parent.jsonl": sessionFile(PARENT_ID, deliveredEntries),
    },
  },
];

// ---------------------------------------------------------------------------
// 临时树 / 归一化
// ---------------------------------------------------------------------------

function materialize(text, root) {
  return String(text).replaceAll(ROOT_PLACEHOLDER, root.replaceAll("\\", "/"));
}

function normalizeText(text, root) {
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  let out = String(text);
  out = out.split(jsonRoot).join(ROOT_PLACEHOLDER);
  out = out.split(root.replaceAll("\\", "/")).join(ROOT_PLACEHOLDER);
  out = out.split(root).join(ROOT_PLACEHOLDER);
  // 路径分隔符统一成 `/`；只处理 JSON 里的 `\\` 对，`\n` 之类的转义保持原样。
  out = out.split("\\\\").join("/");
  return out;
}

function normalizeRemovalLine(line) {
  if (!line.includes('"type":"queued_prompt_removed"')) return line;
  return line
    .replace(/"id":"[^"]*"/, '"id":"<id>"')
    .replace(/"timestamp":"[^"]*"/, '"timestamp":"<timestamp>"');
}

function normalizeTreeText(text, root) {
  return normalizeText(text, root)
    .split("\n")
    .map(normalizeRemovalLine)
    .join("\n");
}

async function walk(dir, prefix, out) {
  let entries;
  try {
    entries = await readdir(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const entry of entries) {
    const relative = `${prefix}/${entry.name}`;
    const absolute = path.join(dir, entry.name);
    if (entry.isDirectory()) await walk(absolute, relative, out);
    else out[relative] = await readFile(absolute, "utf8");
  }
}

async function readTree(root) {
  const out = {};
  for (const relative of ["sessions/state.json", "sessions/parent.jsonl"]) {
    try {
      out[relative] = await readFile(path.join(root, relative), "utf8");
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
  }
  await walk(path.join(root, "sessions", "subagents"), "sessions/subagents", out);
  return Object.fromEntries(
    Object.entries(out)
      .sort(([left], [right]) => left.localeCompare(right))
      .map(([key, value]) => [key, normalizeTreeText(value, root)]),
  );
}

// ---------------------------------------------------------------------------
// 起服务端 / 录制
// ---------------------------------------------------------------------------

function buildEnv(root) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    MEOWCODE_HOME_DIR: root,
    USERPROFILE: root,
    HOME: root,
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_MARKETPLACE_DIR: "",
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
  };
}

function applyEnv(env) {
  for (const key of Object.keys(process.env)) {
    if (key.startsWith("MEOWCODE_")) delete process.env[key];
  }
  Object.assign(process.env, env);
}

async function request(baseUrl, testCase) {
  const init = {
    method: testCase.request.method,
    headers: { authorization: `Bearer ${TOKEN}` },
  };
  if (testCase.request.body !== undefined) {
    init.headers["content-type"] = "application/json";
    init.body = JSON.stringify(testCase.request.body);
  }
  const response = await fetch(`${baseUrl}${testCase.request.path}`, init);
  const text = await response.text();
  return {
    status: response.status,
    contentType: response.headers.get("content-type"),
    cacheControl: response.headers.get("cache-control"),
    bodyText: text,
  };
}

async function recordCase(testCase, startServer) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-subagents-contract-"));
  try {
    for (const [relative, content] of Object.entries(testCase.seed)) {
      const target = path.join(root, relative);
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, materialize(content, root), "utf8");
    }
    await mkdir(path.join(root, "workspace"), { recursive: true });

    applyEnv(buildEnv(root));

    const server = await startServer({ port: 0, token: TOKEN });
    const baseUrl = `http://127.0.0.1:${server.address().port}`;
    try {
      const observation = await request(baseUrl, testCase);
      const bodyText = normalizeText(observation.bodyText, root);
      if (bodyText.includes(root) || bodyText.includes(JSON.stringify(root).slice(1, -1))) {
        throw new Error(`${testCase.name}: the response leaks the temporary root`);
      }
      return {
        status: observation.status,
        contentType: observation.contentType,
        cacheControl: observation.cacheControl,
        bodyText,
        tree: await readTree(root),
      };
    } finally {
      await server.shutdown("test");
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function record() {
  const { startServer } = await import(pathToFileURL(serverScript).href);
  const recorded = [];
  for (const testCase of CASES) {
    recorded.push({ ...testCase, expect: await recordCase(testCase, startServer) });
    console.log(`recorded ${testCase.name}`);
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases: recorded }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} subagent cases to ${path
      .relative(repoRoot, casesPath)
      .split(path.sep)
      .join("/")}`,
  );
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-subagents-contract.mjs record");
  process.exitCode = 1;
}
