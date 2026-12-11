#!/usr/bin/env node
/**
 * 跨进程 `task` 子 Agent 状态恢复的契约 fixtures（`meowcode-rs/fixtures/task-recovery/`）。
 *
 *   node scripts/rust-task-recovery-contract.mjs record   用真实 Node 实现跑矩阵并落盘
 *   node scripts/rust-task-recovery-contract.mjs check    重跑并与已录制内容比对
 *
 * 场景：上一个进程退出时，父会话里留下了 `subagent` 索引条目（`running` / `completed` /
 * `aborted` / `interrupted` / `failed` / 墓碑），子会话转录可能还开着回合。这里只用磁盘上的
 * 假子 Agent 状态，不启动真实模型：
 *
 * - `recover`：`recoverSession(parent)` 的决策（actions / recovery 标记）与父/子文件字节；
 *   Node 不重写 `subagent` 索引，「running 但没进程」靠读侧投影成 `interrupted`。
 * - `list` / `wait` / `interrupt` / `stop`：`runSubagentTask` 的同一批入口，录制模型可见回执、
 *   墓碑条目与文件字节；`live` 数组登记「进程里还在跑」的假子 Agent。
 * - `resume`：`task mode="resume"` / 子 Agent 续聊的恢复路径。子 runtime 被桩掉（模型不跑），
 *   但 `child.switchSession(filePath)` 走真实 `recoverSession`、`setApprovalMode` 按真实键序
 *   落 `session_settings`，父会话的 `subagent` 运行/完成条目与 `subagent_resumed` /
 *   `subagent_completed` 事件全部由真实 `startSubagentResume` / `completeSubagent` 产出。
 * - `session` / `messages` / `abort` / `prompt` / `steer`：真实服务端路由的响应与错误形态。
 *
 * # 确定性
 *
 * - `new Date()` / `Date.now()` 冻结在 `BASE_ISO`；
 * - `crypto.randomUUID()` 递增：`<8 位计数器>-0000-4000-8000-000000000000`。
 *   `newEntryId()` 取前 16 个十六进制码元，计数器占前 8 位，条目 id 因此可区分。
 *   Rust 侧用同样的递增 id 源重放。
 *
 * # 归一化
 *
 * 临时根 → `<root>`（JSON 转义形态、正斜杠形态、原始形态都替换）；JSON 里的 `\\` 统一成
 * 正斜杠。树只收 `sessions/parent.jsonl`、`sessions/state.json` 与 `sessions/subagents/**`
 * （索引缓存 `index.json` 不在契约内）。
 */
import crypto from "node:crypto";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "task-recovery");
const casesPath = path.join(fixturesDir, "cases.json");
const routesPath = path.join(fixturesDir, "routes.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "task-recovery-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const BASE_ISO = "2026-01-01T00:00:00.000Z";
const BASE_MS = Date.parse(BASE_ISO);
const WORKSPACE = `${ROOT_PLACEHOLDER}/workspace`;

const PARENT_ID = "11111111-1111-4111-8111-111111111111";
const OTHER_PARENT_ID = "22222222-2222-4222-8222-222222222222";
const AGENT_A = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const AGENT_B = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const AGENT_C = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

// ---------------------------------------------------------------------------
// 确定性：冻结时钟 + 递增 uuid
// ---------------------------------------------------------------------------

let uuidCounter = 0;
crypto.randomUUID = () => {
  const value = `${uuidCounter.toString(16).padStart(8, "0")}-0000-4000-8000-000000000000`;
  uuidCounter += 1;
  return value;
};
syncBuiltinESMExports();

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

function resetIds() {
  uuidCounter = 0;
}

// ---------------------------------------------------------------------------
// 种子构造
// ---------------------------------------------------------------------------

const entry = (type, id, parentId, fields = {}) => ({
  type,
  id,
  parentId,
  timestamp: BASE_ISO,
  ...fields,
});

const message = (id, parentId, role, content, extra = {}) =>
  entry("message", id, parentId, { message: { role, content, ...extra } });

const turnStart = (turnId, id, parentId, fields = {}) =>
  entry("turn_start", id, parentId, { turnId, ...fields });

const turnEnd = (turnId, id, parentId, status, error) =>
  entry("turn_end", id, parentId, { turnId, status, ...(error ? { error } : {}) });

const subagentEntry = (id, parentId, fields) => entry("subagent", id, parentId, fields);

const approvalRequested = (callId, tool, input, turnId, id, parentId) =>
  entry("approval_requested", id, parentId, { callId, tool, input, turnId });

const recovery = (actions, id, parentId) =>
  entry("recovery", id, parentId, { actions });

const sessionSettings = (fields, id, parentId) =>
  entry("session_settings", id, parentId, fields);

const usageEntry = (fields, id, parentId) => entry("usage", id, parentId, fields);

function sessionFile(id, entries = [], options = {}) {
  const cwd = options.cwd ?? WORKSPACE;
  const header = {
    type: "session",
    version: 2,
    id,
    cwd,
    createdAt: BASE_ISO,
    ...(options.parentSessionId ? { parentSessionId: options.parentSessionId } : {}),
    ...(options.rootSessionId ? { rootSessionId: options.rootSessionId } : {}),
    ...(options.agentKind ? { agentKind: options.agentKind } : {}),
    ...(options.agentType ? { agentType: options.agentType } : {}),
    ...(options.parentCallId ? { parentCallId: options.parentCallId } : {}),
    ...(options.description ? { description: options.description } : {}),
    ...(options.traceId ? { traceId: options.traceId } : {}),
  };
  return `${[header, ...entries].map((item) => JSON.stringify(item)).join("\n")}\n`;
}

const subagentFile = (agentId, entries = [], header = {}) =>
  sessionFile(agentId, entries, {
    parentSessionId: PARENT_ID,
    rootSessionId: PARENT_ID,
    agentKind: "subagent",
    agentType: "general",
    parentCallId: "call-1",
    description: "Worker",
    ...header,
  });

const stateJson = (fields = {}) =>
  JSON.stringify({
    version: 1,
    lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/parent.jsonl`,
    updatedAt: BASE_ISO,
    ...fields,
  });

const runSubagent = (agentId, fields = {}) =>
  subagentEntry(`sa-${agentId.slice(0, 4)}-run`, "m1", {
    agentId,
    callId: `call-${agentId.slice(0, 4)}`,
    description: `Worker ${agentId.slice(0, 4)}`,
    agentType: "general",
    background: true,
    status: "running",
    startedAt: BASE_ISO,
    ...fields,
  });

const finishedSubagent = (agentId, status, fields = {}) =>
  subagentEntry(`sa-${agentId.slice(0, 4)}-end`, "m1", {
    agentId,
    callId: `call-${agentId.slice(0, 4)}`,
    description: `Worker ${agentId.slice(0, 4)}`,
    agentType: "general",
    background: true,
    status,
    startedAt: BASE_ISO,
    endedAt: BASE_ISO,
    durationMs: 5000,
    ...fields,
  });

const parentSeed = (entries) => ({
  "sessions/state.json": stateJson(),
  "sessions/parent.jsonl": sessionFile(PARENT_ID, entries),
});

const childSeed = (agentId, entries, header) => ({
  [`sessions/subagents/${PARENT_ID}/${agentId}.jsonl`]: subagentFile(agentId, entries, header),
});

// ---------------------------------------------------------------------------
// 文件树（只收契约关心的文件）
// ---------------------------------------------------------------------------

async function walk(dir, prefix, out) {
  let entries = [];
  try {
    entries = await readdir(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const item of entries) {
    const relative = `${prefix}/${item.name}`;
    const target = path.join(dir, item.name);
    // 会话索引缓存（size / mtimeMs）不属于契约，也不是确定性的。
    if (item.name === "index.json") continue;
    if (item.isDirectory()) await walk(target, relative, out);
    else out[relative] = await readFile(target, "utf8");
  }
}

function normalizeText(text, root) {
  const quoted = JSON.stringify(root).slice(1, -1);
  let out = text
    .split(quoted)
    .join(ROOT_PLACEHOLDER)
    .split(root.replace(/\\/g, "/"))
    .join(ROOT_PLACEHOLDER)
    .split(root)
    .join(ROOT_PLACEHOLDER);
  out = out.split("\\\\").join("/");
  return out;
}

function normalizeEntryIds(text) {
  return text
    .replace(/"id":"[0-9a-f]{16}"/g, '"id":"<id>"')
    .replace(/"parentId":"[0-9a-f]{16}"/g, '"parentId":"<id>"');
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
      .map(([key, value]) => [key, normalizeText(value, root)]),
  );
}

async function materialize(root, seed) {
  // 占位符只出现在 JSON 字符串里：用正斜杠形态替换，JSON 不需要再转义反斜杠。
  const forwardRoot = root.replace(/\\/g, "/");
  for (const [relative, content] of Object.entries(seed)) {
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    await writeFile(target, content.split(ROOT_PLACEHOLDER).join(forwardRoot), "utf8");
  }
  await mkdir(path.join(root, "workspace"), { recursive: true });
}

// ---------------------------------------------------------------------------
// Node 真实实现
// ---------------------------------------------------------------------------

const load = (relative) => import(pathToFileURL(path.join(repoRoot, "dist", relative)).href);
const { AgentRuntime } = await load("agent/runtime.js");
const { SessionStore } = await load("agent/session-store.js");
const { recoverSession } = await load("agent/session-recovery.js");

const PROVIDERS = [
  { id: "p", name: "P", protocol: "openai-chat-completions", baseUrl: "http://localhost", model: "m" },
];

const call = (args) => ({
  id: "call-task",
  type: "function",
  function: { name: "task", arguments: JSON.stringify(args) },
});

function seedLiveSubagents(runtime, live) {
  for (const item of live ?? []) {
    let resolveCompletion;
    const completion = new Promise((resolve) => {
      resolveCompletion = resolve;
    });
    runtime.liveSubagents.set(item.agentId, {
      runtime: { abort: () => undefined, closeSession: async () => undefined },
      parentSessionId: item.parentSessionId ?? runtime.current?.id ?? PARENT_ID,
      callId: item.callId ?? "call-live",
      description: item.description ?? "Live worker",
      agentType: "general",
      background: item.background ?? true,
      startedAt: item.startedAt ?? BASE_ISO,
      startedAtMs: BASE_MS,
      ...(item.starting ? {} : { completion }),
    });
    if (item.settled) {
      resolveCompletion({ output: "aborted", ok: false, status: "aborted" });
    }
  }
}

function fakeChild(spec, capture) {
  let store = null;
  const child = {
    async switchSession(filePath) {
      store = await SessionStore.load(filePath);
      capture.childRecovery = await recoverSession(store);
      capture.childSettings = store.sessionSettings;
    },
    async setApprovalMode(mode) {
      const settings = capture.childSettings ?? {};
      await store?.appendSessionSettings({
        approvalMode: mode,
        providerId: settings.providerId ?? "p",
        model: settings.model ?? "m",
      });
    },
    abort() {},
    dropPendingSteers() {},
    async flush() {},
    async closeSession() {
      await store?.flush();
      await store?.close();
      store = null;
    },
    async prompt() {
      if (spec.stall) await new Promise(() => undefined);
    },
    lastTurn: { status: spec.turnStatus ?? "completed" },
    ...(spec.error ? { lastError: spec.error } : {}),
    current: {
      messages: spec.report ? [{ role: "assistant", content: spec.report }] : [],
      usageTotals: spec.usage ? { hasUsage: true, ...spec.usage } : undefined,
    },
  };
  return child;
}

async function withRuntime(root, fn) {
  const runtime = new AgentRuntime({
    providers: PROVIDERS,
    sessionsDir: path.join(root, "sessions"),
    homeDir: path.join(root, "home"),
  });
  try {
    return await fn(runtime);
  } finally {
    await runtime.closeSession().catch(() => undefined);
  }
}

async function toolCase(root, testCase) {
  resetIds();
  await materialize(root, testCase.seed);
  return withRuntime(root, async (runtime) => {
    const events = [];
    runtime.onEvent((event) => events.push(event));
    await runtime.switchSession(path.join(root, "sessions", "parent.jsonl"));
    const state = testCase.state ?? {};
    runtime.subagentBudget = state.budget ?? 8;
    runtime.subagentsStartedThisTurn = state.startedThisTurn ?? 0;
    runtime.enableTaskTool = state.taskToolEnabled ?? true;
    seedLiveSubagents(runtime, testCase.live);
    const capture = {};
    if (testCase.op === "resume") {
      const child = fakeChild(testCase.child ?? {}, capture);
      runtime.createSubagentRuntime = () => child;
    }
    const result = await (async () => {
      // `waitForSubagentSettle` 的 3s 计时器被 unref：独立脚本里事件循环会先排空，
      // 用一根真实的 interval 把进程撑到回执返回。
      const keepAlive = setInterval(() => undefined, 500);
      try {
        return await runtime.runSubagentTask(runtime.current, call(testCase.args), testCase.args);
      } finally {
        clearInterval(keepAlive);
      }
    })();
    return {
      result: JSON.stringify(result),
      events: events.map((event) => JSON.stringify(event)),
      ...(capture.childRecovery ? { childRecovery: capture.childRecovery } : {}),
      next: {
        budget: runtime.subagentBudget,
        startedThisTurn: runtime.subagentsStartedThisTurn,
      },
      tree: await readTree(root),
    };
  });
}

async function recoverCase(root, testCase) {
  resetIds();
  await materialize(root, testCase.seed);
  const store = await SessionStore.load(path.join(root, "sessions", "parent.jsonl"));
  const result = await recoverSession(store);
  await store.flush();
  const subagents = store.subagents;
  await store.close();
  return {
    recovery: JSON.stringify(result),
    subagents: JSON.stringify(subagents),
    tree: await readTree(root),
  };
}

// ---------------------------------------------------------------------------
// 核心矩阵
// ---------------------------------------------------------------------------

const openParent = [
  message("m1", null, "user", "keep going"),
  turnStart("turn-1", "ts1", "m1"),
  message("m2", "ts1", "assistant", "working"),
];

const closedParent = [
  message("m1", null, "user", "keep going"),
  turnStart("turn-1", "ts1", "m1"),
  message("m2", "ts1", "assistant", "done"),
  turnEnd("turn-1", "te1", "m2", "completed"),
];

const childClosed = [message("c1", null, "user", "child task"), turnStart("t1", "ct1", "c1"), message("c2", "ct1", "assistant", "child done"), turnEnd("t1", "ce1", "c2", "completed")];
const childOpen = [message("c1", null, "user", "child task"), turnStart("t1", "ct1", "c1"), message("c2", "ct1", "assistant", "partial child")];
const childOpenApproval = [
  ...childOpen,
  approvalRequested("child-call", "run_command", { command: "rm -rf build" }, "t1", "ap1", "c2"),
];

const CASES = [];

function addCase(testCase) {
  CASES.push(testCase);
}

// ---- recover -------------------------------------------------------------

addCase({
  op: "recover",
  name: "recover.no-subagents",
  seed: parentSeed(closedParent),
});
addCase({
  op: "recover",
  name: "recover.single-running-parent-closed",
  seed: { ...parentSeed(closedParent), ...childSeed(AGENT_A, childOpen) },
});
addCase({
  op: "recover",
  name: "recover.multiple-running",
  seed: {
    ...parentSeed([
      ...closedParent,
      runSubagent(AGENT_A),
      runSubagent(AGENT_B),
      finishedSubagent(AGENT_C, "completed"),
    ]),
    ...childSeed(AGENT_A, childOpen),
    ...childSeed(AGENT_B, childClosed),
    ...childSeed(AGENT_C, childClosed),
  },
});
addCase({
  op: "recover",
  name: "recover.completed-unharvested",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed),
  },
});
addCase({
  op: "recover",
  name: "recover.aborted-recorded",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "aborted", { error: "stopped by user" })]),
    ...childSeed(AGENT_A, childClosed),
  },
});
addCase({
  op: "recover",
  name: "recover.stopped-recorded",
  seed: {
    ...parentSeed([
      ...closedParent,
      finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
});
addCase({
  op: "recover",
  name: "recover.running-parent-open",
  seed: { ...parentSeed([...openParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
});
addCase({
  op: "recover",
  name: "recover.parent-open-approval-and-child",
  seed: {
    ...parentSeed([
      ...openParent,
      approvalRequested("call-appr", "write_file", { path: "a.txt", content: "x" }, "turn-1", "ap1", "m2"),
      runSubagent(AGENT_A),
      runSubagent(AGENT_B),
    ]),
    ...childSeed(AGENT_A, childOpenApproval),
    ...childSeed(AGENT_B, childClosed),
  },
});
addCase({
  op: "recover",
  name: "recover.child-open-parent-closed",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpenApproval) },
});
addCase({
  op: "recover",
  name: "recover.stopped-then-parent-open",
  seed: {
    ...parentSeed([
      ...openParent,
      finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childOpen),
  },
});
addCase({
  op: "recover",
  name: "recover.idempotent-second-load",
  seed: {
    ...parentSeed([
      ...closedParent,
      turnStart("turn-2", "ts2", "m2"),
      turnEnd("turn-2", "te2", "ts2", "interrupted", "The app was restarted before this turn completed."),
      recovery(["closed interrupted turn"], "rec1", "te2"),
      runSubagent(AGENT_A),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
});

// ---- list ----------------------------------------------------------------

const listState = (extra = {}) => ({ budget: 8, startedThisTurn: 0, ...extra });

addCase({
  op: "list",
  name: "list.empty",
  seed: parentSeed(closedParent),
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.single-running",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.multiple-running",
  seed: {
    ...parentSeed([...closedParent, runSubagent(AGENT_A), runSubagent(AGENT_B)]),
    ...childSeed(AGENT_A, childOpen),
    ...childSeed(AGENT_B, childOpen),
  },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.completed",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.aborted",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "aborted", { error: "stopped by user" })]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.interrupted",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "interrupted")]),
    ...childSeed(AGENT_A, childOpen),
  },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.failed",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "failed", { error: "provider failed" })]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.stopped",
  seed: {
    ...parentSeed([
      ...closedParent,
      finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.live-running",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: false }],
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.live-and-persisted",
  seed: {
    ...parentSeed([
      ...closedParent,
      runSubagent(AGENT_A),
      runSubagent(AGENT_B),
      finishedSubagent(AGENT_C, "completed"),
    ]),
    ...childSeed(AGENT_A, childOpen),
    ...childSeed(AGENT_B, childOpen),
    ...childSeed(AGENT_C, childClosed),
  },
  live: [{ agentId: AGENT_B, settled: false }],
  args: { mode: "list" },
  state: listState(),
});
addCase({
  op: "list",
  name: "list.duration-and-role",
  seed: {
    ...parentSeed([
      ...closedParent,
      subagentEntry("sa-a", "m1", {
        agentId: AGENT_A,
        callId: "call-a",
        description: "Explore the parser",
        agentType: "explore",
        background: false,
        status: "completed",
        startedAt: BASE_ISO,
        endedAt: BASE_ISO,
        durationMs: 460,
      }),
      subagentEntry("sa-b", "sa-a", {
        agentId: AGENT_B,
        callId: "call-b",
        description: "Review the diff",
        status: "completed",
        startedAt: BASE_ISO,
        endedAt: BASE_ISO,
        durationMs: 5600,
      }),
    ]),
    ...childSeed(AGENT_A, childClosed),
    ...childSeed(AGENT_B, childClosed),
  },
  args: { mode: "list" },
  state: listState(),
});

// ---- wait ----------------------------------------------------------------

const waitArgs = (agentId, timeout = 1000) => ({
  mode: "wait",
  description: "wait",
  agent_id: agentId,
  timeout_ms: timeout,
});

addCase({
  op: "wait",
  name: "wait.running-stale",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.running-live",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: false }],
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.live-starting",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, starting: true }],
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.completed-with-report",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, [
      ...childClosed,
      message("c3", "ce1", "assistant", "  final child report  "),
    ]),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.completed-with-summary-usage",
  seed: {
    ...parentSeed([
      ...closedParent,
      finishedSubagent(AGENT_A, "completed", {
        usage: { inputTokens: 7, outputTokens: 9, cacheReadTokens: 2, cacheWriteTokens: 1 },
      }),
    ]),
    ...childSeed(AGENT_A, [
      ...childClosed,
      message("c3", "ce1", "assistant", "usage report"),
    ]),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.completed-missing-transcript",
  seed: parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.completed-wrong-owner",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed, { parentSessionId: OTHER_PARENT_ID }),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.aborted-with-error",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "aborted", { error: "stopped by user" })]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.aborted-no-error",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "aborted")]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.interrupted-with-error",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "interrupted", { error: "restart" })]),
    ...childSeed(AGENT_A, childOpen),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.failed-with-error",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "failed", { error: "provider failed" })]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.failed-no-error",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "failed")]),
    ...childSeed(AGENT_A, [
      ...childClosed,
      message("c3", "ce1", "assistant", "fallback report"),
    ]),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.not-found",
  seed: parentSeed(closedParent),
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.foreground",
  seed: {
    ...parentSeed([
      ...closedParent,
      subagentEntry("sa-a", "m1", {
        agentId: AGENT_A,
        callId: "call-a",
        description: "Foreground worker",
        background: false,
        status: "completed",
        startedAt: BASE_ISO,
        endedAt: BASE_ISO,
      }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: waitArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.invalid-id",
  seed: parentSeed(closedParent),
  args: waitArgs("not-a-uuid"),
  state: listState(),
});
addCase({
  op: "wait",
  name: "wait.unknown-valid-id",
  seed: parentSeed(closedParent),
  args: waitArgs(AGENT_B),
  state: listState(),
});

// ---- interrupt -----------------------------------------------------------

const interruptArgs = (agentId) => ({ mode: "interrupt", description: "stop", agent_id: agentId });

addCase({
  op: "interrupt",
  name: "interrupt.missing-id",
  seed: parentSeed(closedParent),
  args: { mode: "interrupt", description: "stop" },
  state: listState(),
});
addCase({
  op: "interrupt",
  name: "interrupt.stale",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  args: interruptArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "interrupt",
  name: "interrupt.unknown",
  seed: parentSeed(closedParent),
  args: interruptArgs(AGENT_B),
  state: listState(),
});
addCase({
  op: "interrupt",
  name: "interrupt.live-settled",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: true }],
  args: interruptArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "interrupt",
  name: "interrupt.live-stopping",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: false }],
  args: interruptArgs(AGENT_A),
  state: listState(),
});

// ---- stop ----------------------------------------------------------------

const stopArgs = (agentId) => ({ mode: "stop", description: "stop", agent_id: agentId });

addCase({
  op: "stop",
  name: "stop.missing-id",
  seed: parentSeed(closedParent),
  args: { mode: "stop", description: "stop" },
  state: listState(),
});
addCase({
  op: "stop",
  name: "stop.unknown",
  seed: parentSeed(closedParent),
  args: stopArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "stop",
  name: "stop.cross-parent",
  seed: {
    ...parentSeed(closedParent),
    [`sessions/subagents/${OTHER_PARENT_ID}/${AGENT_A}.jsonl`]: subagentFile(AGENT_A, childClosed, {
      parentSessionId: OTHER_PARENT_ID,
    }),
  },
  args: stopArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "stop",
  name: "stop.stale-running",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  args: stopArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "stop",
  name: "stop.already-stopped",
  seed: {
    ...parentSeed([
      ...closedParent,
      finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: stopArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "stop",
  name: "stop.live-settled",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: true }],
  args: stopArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "stop",
  name: "stop.live-stopping",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: false }],
  args: stopArgs(AGENT_A),
  state: listState(),
});

// ---- resume --------------------------------------------------------------

const resumeArgs = (agentId, extra = {}) => ({
  mode: "resume",
  description: "Continue worker",
  prompt: "keep going",
  agent_id: agentId,
  ...extra,
});

addCase({
  op: "resume",
  name: "resume.missing-agent-id",
  seed: { ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]), ...childSeed(AGENT_A, childClosed) },
  args: { mode: "resume", description: "Continue worker", prompt: "keep going" },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.missing-message",
  seed: { ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]), ...childSeed(AGENT_A, childClosed) },
  args: { mode: "resume", description: "", prompt: "", agent_id: AGENT_A },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.live-still-running",
  seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]), ...childSeed(AGENT_A, childOpen) },
  live: [{ agentId: AGENT_A, settled: false }],
  args: resumeArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.stopped",
  seed: {
    ...parentSeed([
      ...closedParent,
      finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.invalid-id",
  seed: { ...parentSeed(closedParent), ...childSeed(AGENT_A, childClosed) },
  args: resumeArgs("not-a-uuid"),
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.not-found",
  seed: parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
  args: resumeArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.wrong-owner",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed, { parentSessionId: OTHER_PARENT_ID }),
  },
  args: resumeArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.completed",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  child: { report: "  resumed report  ", usage: { inputTokens: 10, outputTokens: 20 } },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.aborted",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "aborted", { error: "stopped by user" })]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  child: { report: "resumed after abort" },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.interrupted-open-child",
  seed: {
    ...parentSeed([...closedParent, runSubagent(AGENT_A)]),
    ...childSeed(AGENT_A, childOpen),
  },
  args: resumeArgs(AGENT_A),
  child: { report: "recovered then resumed" },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.child-open-with-approval",
  seed: {
    ...parentSeed([...closedParent, runSubagent(AGENT_A)]),
    ...childSeed(AGENT_A, childOpenApproval),
  },
  args: resumeArgs(AGENT_A),
  child: { report: "approval settled" },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.prompt-whitespace-uses-description",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A, { prompt: "   " }),
  child: { report: "used description" },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.budget-exhausted",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  state: listState({ budget: 0 }),
  child: { report: "never" },
});
addCase({
  op: "resume",
  name: "resume.child-failed",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "failed", { error: "old failure" })]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  child: { turnStatus: "error", error: "boom" },
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.child-aborted",
  seed: {
    ...parentSeed([...closedParent, finishedSubagent(AGENT_A, "aborted")]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  child: { turnStatus: "aborted" },
  state: listState(),
});

// Resume 之后立刻再中止：同一份父会话上 stop → resume 被墓碑拒绝。
addCase({
  op: "stop",
  name: "stop.after-resume-entry",
  seed: {
    ...parentSeed([
      ...closedParent,
      runSubagent(AGENT_A),
      finishedSubagent(AGENT_A, "completed", { endedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: stopArgs(AGENT_A),
  state: listState(),
});
addCase({
  op: "resume",
  name: "resume.after-stop-entry",
  seed: {
    ...parentSeed([
      ...closedParent,
      runSubagent(AGENT_A),
      finishedSubagent(AGENT_A, "completed", { endedAt: BASE_ISO }),
      finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
    ]),
    ...childSeed(AGENT_A, childClosed),
  },
  args: resumeArgs(AGENT_A),
  state: listState(),
});

// ---------------------------------------------------------------------------
// 路由矩阵（真实服务端）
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

async function request(baseUrl, routeCase) {
  const init = {
    method: routeCase.request.method,
    headers: { authorization: `Bearer ${TOKEN}` },
  };
  if (routeCase.request.body !== undefined) {
    init.headers["content-type"] = "application/json";
    init.body = JSON.stringify(routeCase.request.body);
  }
  const response = await fetch(`${baseUrl}${routeCase.request.path}`, init);
  return {
    status: response.status,
    contentType: response.headers.get("content-type"),
    cacheControl: response.headers.get("cache-control"),
    bodyText: await response.text(),
  };
}

const messagesSeed = (parentEntries, childEntries, header) => ({
  "sessions/state.json": stateJson(),
  "sessions/parent.jsonl": sessionFile(PARENT_ID, parentEntries),
  [`sessions/subagents/${PARENT_ID}/${AGENT_A}.jsonl`]: subagentFile(AGENT_A, childEntries, header),
});

const ROUTES = [
  {
    name: "session.running-projects-interrupted",
    request: { method: "GET", path: "/session" },
    seed: {
      ...parentSeed([
        ...closedParent,
        runSubagent(AGENT_A),
        finishedSubagent(AGENT_B, "completed"),
        finishedSubagent(AGENT_C, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
      ]),
      ...childSeed(AGENT_A, childOpen),
    },
  },
  {
    name: "session.no-subagents",
    request: { method: "GET", path: "/session" },
    seed: parentSeed(closedParent),
  },
  {
    name: "messages.running-open-turn",
    request: { method: "GET", path: `/session/subagents/${AGENT_A}/messages` },
    seed: messagesSeed([...closedParent, runSubagent(AGENT_A)], childOpen),
  },
  {
    name: "messages.running-closed-completed",
    request: { method: "GET", path: `/session/subagents/${AGENT_A}/messages` },
    seed: messagesSeed([...closedParent, runSubagent(AGENT_A)], childClosed),
  },
  {
    name: "messages.stale-error",
    request: { method: "GET", path: `/session/subagents/${AGENT_A}/messages` },
    seed: messagesSeed(
      [...closedParent, runSubagent(AGENT_A)],
      [message("c1", null, "user", "child task"), turnEnd("t1", "ce1", "c1", "error", "boom")],
    ),
  },
  {
    name: "messages.stopped-aborted",
    request: { method: "GET", path: `/session/subagents/${AGENT_A}/messages` },
    seed: messagesSeed(
      [
        ...closedParent,
        finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
      ],
      [message("c1", null, "user", "child task"), turnEnd("t1", "ce1", "c1", "aborted")],
    ),
  },
  {
    name: "messages.missing-transcript",
    request: { method: "GET", path: `/session/subagents/${AGENT_A}/messages` },
    seed: { ...parentSeed([...closedParent, runSubagent(AGENT_A)]) },
  },
  {
    name: "abort.not-running",
    request: { method: "POST", path: `/session/subagents/${AGENT_A}/abort` },
    seed: messagesSeed([...closedParent, runSubagent(AGENT_A)], childOpen),
  },
  {
    name: "abort.invalid-id",
    request: { method: "POST", path: "/session/subagents/not-a-uuid/abort" },
    seed: parentSeed(closedParent),
  },
  {
    name: "abort.no-session",
    request: { method: "POST", path: `/session/subagents/${AGENT_A}/abort` },
    seed: {},
  },
  {
    name: "prompt.stopped",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_A}/prompt`,
      body: { message: "again" },
    },
    seed: messagesSeed(
      [
        ...closedParent,
        finishedSubagent(AGENT_A, "aborted", { error: "stopped by task tool", stoppedAt: BASE_ISO }),
      ],
      childClosed,
    ),
  },
  {
    name: "prompt.missing-transcript",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_A}/prompt`,
      body: { message: "again" },
    },
    seed: parentSeed([...closedParent, finishedSubagent(AGENT_A, "completed")]),
  },
  {
    name: "prompt.empty-message",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_A}/prompt`,
      body: { message: "   " },
    },
    seed: messagesSeed([...closedParent, finishedSubagent(AGENT_A, "completed")], childClosed),
  },
  {
    name: "prompt.resume-no-provider",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_A}/prompt`,
      body: { message: "keep going" },
    },
    seed: messagesSeed([...closedParent, runSubagent(AGENT_A)], childOpen),
  },
  {
    name: "prompt.resume-open-child-no-provider",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_A}/prompt`,
      body: { message: "keep going" },
    },
    seed: messagesSeed([...closedParent, runSubagent(AGENT_A)], childOpenApproval),
  },
  {
    name: "steer.not-running",
    request: {
      method: "POST",
      path: `/session/subagents/${AGENT_A}/steer`,
      body: { message: "look here" },
    },
    seed: messagesSeed([...closedParent, runSubagent(AGENT_A)], childOpen),
  },
];

// ---------------------------------------------------------------------------
// 录制
// ---------------------------------------------------------------------------

async function recordCore() {
  const recorded = [];
  for (const testCase of CASES) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-task-recovery-"));
    try {
      const expect =
        testCase.op === "recover"
          ? await recoverCase(root, testCase)
          : await toolCase(root, testCase);
      recorded.push({ ...testCase, expect });
      console.log(`recorded ${testCase.name}`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  return {
    source: {
      module: "dist/agent/runtime.js + dist/agent/session-recovery.js",
      functions: [
        "recoverSession",
        "AgentRuntime.runSubagentTask",
        "AgentRuntime.startSubagentResume",
        "AgentRuntime.completeSubagent",
        "SessionStore.subagents",
      ],
      stub: "AgentRuntime.createSubagentRuntime（resume 的模型跑子回合被桩掉；switchSession 走真实 recoverSession）",
      normalization: {
        clock: BASE_ISO,
        uuid: "<8 位十六进制计数器>-0000-4000-8000-000000000000（每次用例从 0 开始）",
        root: ROOT_PLACEHOLDER,
      },
    },
    cases: recorded,
  };
}

async function recordRoutes(startServer) {
  const recorded = [];
  for (const routeCase of ROUTES) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-task-recovery-route-"));
    try {
      resetIds();
      await materialize(root, routeCase.seed);
      applyEnv(buildEnv(root));
      const server = await startServer({ port: 0, token: TOKEN });
      const baseUrl = `http://127.0.0.1:${server.address().port}`;
      if (process.env.DEBUG_RECORD) {
        console.log(
          `[debug] ${routeCase.name} sessionsDir=${process.env.MEOWCODE_SESSIONS_DIR} state=${await readFile(
            path.join(root, "sessions", "state.json"),
            "utf8",
          ).catch(() => "<missing>")}`,
        );
      }
      try {
        const observation = await request(baseUrl, routeCase);
        const bodyText = normalizeText(observation.bodyText, root);
        if (bodyText.includes(root)) {
          throw new Error(`${routeCase.name}: the response leaks the temporary root`);
        }
        recorded.push({
          ...routeCase,
          expect: {
            status: observation.status,
            contentType: observation.contentType,
            cacheControl: observation.cacheControl,
            bodyText,
            tree: Object.fromEntries(
              Object.entries(await readTree(root)).map(([key, value]) => [
                key,
                normalizeEntryIds(value),
              ]),
            ),
          },
        });
        console.log(`recorded ${routeCase.name}`);
      } finally {
        await server.shutdown("test");
      }
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  return { token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases: recorded };
}

async function record() {
  const core = process.env.DEBUG_ROUTES_ONLY
    ? { source: {}, cases: [] }
    : await recordCore();
  const { startServer } = await import(pathToFileURL(serverScript).href);
  const routes = await recordRoutes(startServer);
  if (process.env.DEBUG_ROUTES_ONLY) {
    await mkdir(fixturesDir, { recursive: true });
    await writeFile(routesPath, `${JSON.stringify(routes, null, 2)}\n`, "utf8");
    console.log(`debug recorded ${routes.cases.length} route cases`);
    return;
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(casesPath, `${JSON.stringify(core, null, 2)}\n`, "utf8");
  await writeFile(routesPath, `${JSON.stringify(routes, null, 2)}\n`, "utf8");
  console.log(
    `recorded ${core.cases.length} core + ${routes.cases.length} route cases -> ${path
      .relative(repoRoot, fixturesDir)
      .split(path.sep)
      .join("/")}`,
  );
}

async function check() {
  const core = await recordCore();
  const { startServer } = await import(pathToFileURL(serverScript).href);
  const routes = await recordRoutes(startServer);
  const expectedCore = await readFile(casesPath, "utf8");
  const expectedRoutes = await readFile(routesPath, "utf8");
  let failed = false;
  if (expectedCore !== `${JSON.stringify(core, null, 2)}\n`) {
    console.error("cases.json drifted; rerun with `record` after reviewing the diff");
    failed = true;
  }
  if (expectedRoutes !== `${JSON.stringify(routes, null, 2)}\n`) {
    console.error("routes.json drifted; rerun with `record` after reviewing the diff");
    failed = true;
  }
  if (failed) process.exit(1);
  console.log(`ok: ${core.cases.length} core + ${routes.cases.length} route cases match`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-task-recovery-contract.mjs record|check");
  process.exitCode = 1;
}
