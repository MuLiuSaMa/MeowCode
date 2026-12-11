#!/usr/bin/env node
/**
 * `task` 工具契约的 fixtures（`meowcode-rs/fixtures/task/task-contract.json`）。
 *
 *   node scripts/rust-task-contract.mjs record   用 Node 的真实实现跑矩阵并落盘
 *   node scripts/rust-task-contract.mjs check    重跑并与已录制内容比对
 *
 * 只录「派发 / 并发 / 回执」的确定性部分：模型调用被桩掉（假 child runtime +
 * 假 SessionStore），但入参门禁、并发准入、prompt 派生、回执拼装、事件 payload
 * 全部走 `dist/` 里的真实函数。id 与时间戳在入档前归一成固定值，其余字节原样
 * 保留（`JSON.stringify` 原文，键序即真实产出的键序）。
 *
 * 覆盖：
 * - `validate`：`validateToolInput("task", raw)` 的接受 / 拒绝与原因；
 * - `reject`：`formatToolRejection` 的完整模型可见文案（含长参数截断）；
 * - `note`：`subagentStartsLeftNote` 的并发占用提示；
 * - `spawn`：`runSubagentTask` 的准入、派生 prompt、成功 / 后台 / 失败回执与
 *   `subagent_started` / `subagent_completed` 事件；
 * - `receipt`：`completeSubagent` 的完成 / 中止 / 失败回执与后台通知。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "task");
const fixtureFile = path.join(fixturesDir, "task-contract.json");

const load = (relative) =>
  import(pathToFileURL(path.join(repoRoot, "dist", relative)).href);

const { validateToolInput } = await load("agent/tool-input.js");
const { formatToolRejection } = await load("agent/tool-feedback.js");
const { AgentRuntime } = await load("agent/runtime.js");
const { SessionStore } = await load("agent/session-store.js");

/** 归一化占位：真实 uuid / 时间戳在入档前替换成这些固定值。 */
const FIXED_ID = "00000000-0000-4000-8000-000000000000";
const FIXED_STARTED = "2026-01-01T00:00:00.000Z";
const FIXED_ENDED = "2026-01-01T00:00:01.000Z";
const FIXED_DURATION = 1000;
const SESSIONS_DIR = path.join(tmpdir(), "meowcode-task-contract");
const PROVIDERS = [{ id: "p", name: "P", baseUrl: "http://localhost", model: "m" }];

const cases = [];
function add(op, name, payload, result) {
  cases.push({ op, name, ...payload, result });
}

const json = (value) => JSON.stringify(value);

function normalize(text, agentId) {
  return agentId ? text.split(agentId).join(FIXED_ID) : text;
}

function normalizeEvent(event, agentId) {
  const copy = { ...event };
  if (copy.agentId === agentId) copy.agentId = FIXED_ID;
  if ("startedAt" in copy) copy.startedAt = FIXED_STARTED;
  if ("endedAt" in copy) copy.endedAt = FIXED_ENDED;
  if ("durationMs" in copy) copy.durationMs = FIXED_DURATION;
  return json(copy);
}

async function makeRuntime({ profile = "standard", state, session }) {
  const runtime = new AgentRuntime({ providers: PROVIDERS, sessionsDir: SESSIONS_DIR });
  if (profile !== "standard") await runtime.setAgentProfile(profile);
  const events = [];
  runtime.emit = (event) => events.push(event);
  runtime.subagentBudget = state.budget;
  runtime.subagentsStartedThisTurn = state.startedThisTurn;
  runtime.startingSubagents = state.starting;
  runtime.enableTaskTool = state.taskToolEnabled;
  for (let index = 0; index < state.liveForeground; index += 1) {
    runtime.liveSubagents.set(`fg-${index}`, {
      background: false,
      parentSessionId: session.id,
      requestedAbort: false,
    });
  }
  for (let index = 0; index < state.liveBackground; index += 1) {
    runtime.liveSubagents.set(`bg-${index}`, {
      background: true,
      parentSessionId: session.id,
      requestedAbort: false,
    });
  }
  return { runtime, events };
}

function makeSession({ parentGoal, plan }) {
  return {
    id: "sess-task",
    cwd: process.cwd(),
    traceId: "trace-task",
    messages: parentGoal ? [{ role: "user", content: parentGoal }] : [],
    effectiveMessages: [],
    currentPlan: plan ?? null,
    subagents: [],
    appendSubagent: async () => undefined,
    appendContextNote: async () => undefined,
    flush: async () => undefined,
  };
}

function makeChild({ status = "completed", report = "", error, usage, stall = false }) {
  const turnStatus =
    status === "completed" ? "completed" : status === "aborted" ? "aborted" : "error";
  const child = {
    switchSession: async () => undefined,
    setApprovalMode: async () => undefined,
    abort: () => undefined,
    dropPendingSteers: () => undefined,
    flush: async () => undefined,
    closeSession: async () => undefined,
    prompt: stall ? () => new Promise(() => undefined) : async () => undefined,
    lastTurn: { status: turnStatus },
    lastError: error,
    current: {
      appendTitle: async () => undefined,
      flush: async () => undefined,
      messages: report ? [{ role: "assistant", content: report }] : [],
      usageTotals: usage
        ? { hasUsage: true, ...usage }
        : undefined,
    },
  };
  return child;
}

function fakeStore() {
  return {
    appendMessage: async () => undefined,
    appendContextNote: async () => undefined,
    appendSubagent: async () => undefined,
    flush: async () => undefined,
  };
}

/** 子 Agent 的创建只保留真实流程，模型与会话落盘都换成桩。 */
function stubBegin(runtime, child) {
  runtime.createSubagentRuntime = () => child;
  SessionStore.create = async (_filePath, _cwd, options) => ({
    id: options.id,
    ...fakeStore(),
  });
}

const call = (id = "call-task") => ({
  id,
  type: "function",
  function: { name: "task", arguments: "{}" },
});

function stateOf({ profile, maxForeground, liveForeground = 0, liveBackground = 0, starting = 0, startedThisTurn = 0, budget = 8, taskToolEnabled = true, allowedRoles }) {
  return {
    profile,
    profileName: profile === "minimal" ? "极简 Agent" : profile === "complex" ? "复杂 Agent" : "标准 Agent",
    maxForeground,
    liveForeground,
    liveBackground,
    starting,
    startedThisTurn,
    budget,
    taskToolEnabled,
    allowedRoles,
  };
}

const STANDARD_ROLES = ["general", "explore", "planner", "implementer", "reviewer", "verifier", "custom"];
const MINIMAL_ROLES = ["general", "explore"];

async function spawnCase(name, { profile = "standard", state: stateInput, args, session: sessionInput, begin }) {
  const state = stateInput ?? stateOf({ profile, maxForeground: profile === "minimal" ? 1 : 3, allowedRoles: profile === "minimal" ? MINIMAL_ROLES : STANDARD_ROLES });
  const session = makeSession(sessionInput ?? {});
  const { runtime, events } = await makeRuntime({ profile, state, session });
  const child = begin.kind === "start_error"
    ? null
    : makeChild({
        status: begin.status ?? "completed",
        report: begin.report ?? "",
        error: begin.error,
        usage: begin.usage,
        stall: begin.kind === "background",
      });
  if (begin.kind === "start_error") {
    runtime.createSubagentRuntime = () => {
      throw new Error(begin.error);
    };
  } else {
    stubBegin(runtime, child);
  }
  const originalCreate = SessionStore.create;
  let result;
  try {
    result = await runtime.runSubagentTask(session, call(), args);
  } finally {
    SessionStore.create = originalCreate;
  }
  const agentId = events.find((event) => event.type === "subagent_started")?.agentId;
  add(
    "spawn",
    name,
    { state, args: json(args), session: sessionInput ?? {}, begin },
    {
      result: normalize(json(result), agentId),
      events: events.map((event) => normalizeEvent(event, agentId)),
      next: {
        budget: runtime.subagentBudget,
        startedThisTurn: runtime.subagentsStartedThisTurn,
        liveForeground: [...runtime.liveSubagents.values()].filter((item) => !item.background).length,
        liveBackground: [...runtime.liveSubagents.values()].filter((item) => item.background).length,
      },
    },
  );
}

async function receiptCase(name, { status = "completed", report = "", error, usage, background = false, description = "Look" }) {
  const runtime = new AgentRuntime({ providers: PROVIDERS, sessionsDir: SESSIONS_DIR });
  const events = [];
  runtime.emit = (event) => events.push(event);
  const notes = [];
  const session = makeSession({});
  session.appendContextNote = async (text) => notes.push(text);
  const child = makeChild({ status, report, error, usage });
  const result = await runtime.completeSubagent({
    session,
    child,
    agentId: FIXED_ID,
    callId: "call-task",
    description,
    agentType: "general",
    background,
    prompt: "do it",
    startedAt: FIXED_STARTED,
    startedAtMs: Date.now() - FIXED_DURATION,
    observations: { filesChanged: new Set(), commands: [], pendingCommands: new Map() },
  });
  add(
    "receipt",
    name,
    { status, report, ...(error !== undefined ? { error } : {}), ...(usage ? { usage } : {}), background, description },
    {
      result: json(result),
      events: events.map((event) => normalizeEvent(event, FIXED_ID)),
      note: notes.length ? normalize(notes[0], FIXED_ID) : null,
    },
  );
}

// ---------------------------------------------------------------------------
// 入参门禁（真实 `validateToolInput`）
// ---------------------------------------------------------------------------
const VALIDATE_CASES = [
  ["spawn-minimal", { description: "Look" }],
  ["spawn-null-mode", { mode: null, description: "Look" }],
  ["spawn-numeric-mode", { mode: 1, description: "Look" }],
  ["mode-unknown", { mode: "explore", description: "Look" }],
  ["mode-case-sensitive", { mode: "Spawn", description: "Look" }],
  ["missing-description", {}],
  ["description-not-string", { description: 1 }],
  ["description-null", { description: null }],
  ["description-empty", { description: "" }],
  ["description-spaces", { description: "   " }],
  ["fork-ok", { mode: "fork", description: "Fork it" }],
  ["resume-ok", { mode: "resume", description: "Again", agent_id: "abc" }],
  ["resume-missing-description", { mode: "resume", agent_id: "abc" }],
  ["resume-missing-agent", { mode: "resume", description: "Again" }],
  ["resume-empty-agent", { mode: "resume", description: "Again", agent_id: "  " }],
  ["resume-agent-not-string", { mode: "resume", description: "Again", agent_id: 7 }],
  ["wait-ok", { mode: "wait", agent_id: "abc" }],
  ["wait-missing-agent", { mode: "wait" }],
  ["list-ok", { mode: "list" }],
  ["interrupt-ok", { mode: "interrupt", agent_id: "abc" }],
  ["interrupt-missing-agent", { mode: "interrupt" }],
  ["stop-ok", { mode: "stop", agent_id: "abc" }],
  ["stop-empty-agent", { mode: "stop", agent_id: "" }],
  ["array-root", []],
  ["string-root", '"task"'],
  ["null-root", null],
  ["number-root", 3],
  ["empty-arguments", ""],
  ["whitespace-arguments", "  \n\t "],
  ["unknown-fields-ok", { description: "Look", whatever: { deep: [1, 2] } }],
];

for (const [name, value] of VALIDATE_CASES) {
  const raw = typeof value === "string" ? value : json(value);
  const validation = validateToolInput("task", raw);
  const result = validation.ok
    ? json({ ok: true, mode: validation.input.mode ?? "spawn" })
    : json({ ok: false, error: validation.error });
  add("validate", name, { raw }, result);
}

// JSON 解析失败的 reason 来自 V8 的措辞，不逐字节对齐，只录「拒绝」这件事。
for (const [name, raw] of [
  ["malformed-truncated", '{"description":'],
  ["malformed-token", "{bad}"],
  ["malformed-trailing-comma", '{"description":"x",}'],
]) {
  const validation = validateToolInput("task", raw);
  add("validate", name, { raw }, json({ ok: validation.ok }));
}

// ---------------------------------------------------------------------------
// 拒绝文案（真实 `formatToolRejection`）
// ---------------------------------------------------------------------------
const REJECTIONS = [
  ["short", '{"description":1}', 'missing required string argument "description" (required: description).'],
  ["multiline", '{\n  "description": 1,\n  "x": 2\n}', 'argument "description" must not be empty.'],
  ["long", `{"description":"${"x".repeat(300)}"}`, 'argument "mode" must be one of: spawn, resume, fork, wait, list, interrupt, stop.'],
  ["long-emoji", `{"description":"${"\u{1F600}".repeat(150)}"}`, "tool arguments must be a JSON object."],
  ["exactly-240", `{"description":"${"y".repeat(220)}"}`, "tool arguments must be a JSON object."],
  ["whitespace-only", "   \n\t ", "tool arguments must be a JSON object."],
  ["empty", "", "tool arguments must be a JSON object."],
  ["no-raw-line", "{}", "tool arguments must be a JSON object."],
];

for (const [name, raw, reason] of REJECTIONS) {
  add(
    "reject",
    name,
    { raw, reason },
    formatToolRejection({ tool: "task", kind: "invalid_arguments", reason, rawArguments: raw }),
  );
}

// ---------------------------------------------------------------------------
// 并发占用提示（真实 `subagentStartsLeftNote`）
// ---------------------------------------------------------------------------
for (const [name, profile, live, started, max] of [
  ["idle", "standard", 0, 0, 3],
  ["one-running", "standard", 1, 2, 3],
  ["full", "standard", 3, 7, 3],
  ["minimal", "minimal", 1, 1, 1],
  ["complex", "complex", 4, 5, 5],
]) {
  const runtime = new AgentRuntime({ providers: PROVIDERS, sessionsDir: SESSIONS_DIR });
  if (profile !== "standard") await runtime.setAgentProfile(profile);
  runtime.subagentsStartedThisTurn = started;
  for (let index = 0; index < live; index += 1) {
    runtime.liveSubagents.set(`live-${index}`, { background: false, requestedAbort: false });
  }
  add("note", name, { profile, live, started, max }, runtime.subagentStartsLeftNote());
}

// ---------------------------------------------------------------------------
// 派发（真实 `runSubagentTask`，模型调用桩掉）
// ---------------------------------------------------------------------------
await spawnCase("completed-derived", {
  args: { description: "Look around" },
  session: {
    parentGoal: "Ship the task module",
    plan: {
      steps: [
        { title: "Read Node", status: "in_progress" },
        { title: "Write Rust", status: "pending" },
      ],
      explanation: "ignored",
    },
  },
  begin: { kind: "completed", report: "  Real report  " },
});

await spawnCase("completed-explicit-prompt", {
  args: { description: "Look around", prompt: "  do it  " },
  begin: { kind: "completed", report: "done" },
});

await spawnCase("completed-whitespace-prompt", {
  args: { description: "Look around", prompt: "   " },
  session: { parentGoal: "  Parent goal  " },
  begin: { kind: "completed", report: "" },
});

await spawnCase("fork-general", {
  args: { mode: "fork", description: "Forked task" },
  session: { parentGoal: "Parent goal", plan: { steps: [{ title: "One", status: "pending" }] } },
  begin: { kind: "completed", report: "fork report" },
});

await spawnCase("fork-reviewer", {
  args: { mode: "fork", description: "Forked task", agent_type: "reviewer" },
  begin: { kind: "completed", report: "never" },
});

await spawnCase("role-not-allowed", {
  profile: "minimal",
  args: { description: "Review", agent_type: "reviewer" },
  begin: { kind: "completed", report: "never" },
});

await spawnCase("role-unknown", {
  args: { description: "Review", agent_type: "bogus" },
  begin: { kind: "completed", report: "never" },
});

await spawnCase("background", {
  args: { description: "Long job", background: true },
  begin: { kind: "background" },
});

await spawnCase("foreground-limit", {
  args: { description: "Blocked" },
  state: stateOf({ profile: "standard", maxForeground: 3, liveForeground: 3, startedThisTurn: 3, allowedRoles: STANDARD_ROLES }),
  begin: { kind: "completed", report: "never" },
});

await spawnCase("foreground-limit-with-starting", {
  args: { description: "Blocked" },
  state: stateOf({ profile: "standard", maxForeground: 3, liveForeground: 2, starting: 1, startedThisTurn: 2, allowedRoles: STANDARD_ROLES }),
  begin: { kind: "completed", report: "never" },
});

await spawnCase("background-limit", {
  args: { description: "Blocked", background: true },
  state: stateOf({ profile: "standard", maxForeground: 3, liveBackground: 4, startedThisTurn: 4, allowedRoles: STANDARD_ROLES }),
  begin: { kind: "background" },
});

await spawnCase("budget-exhausted", {
  args: { description: "No budget" },
  state: stateOf({ profile: "standard", maxForeground: 3, budget: 0, allowedRoles: STANDARD_ROLES }),
  begin: { kind: "completed", report: "never" },
});

await spawnCase("nesting-disabled", {
  args: { description: "Nested" },
  state: stateOf({ profile: "standard", maxForeground: 3, taskToolEnabled: false, allowedRoles: STANDARD_ROLES }),
  begin: { kind: "completed", report: "never" },
});

await spawnCase("start-error", {
  args: { description: "Boom" },
  begin: { kind: "start_error", error: "disk full" },
});

await spawnCase("description-100", {
  args: { description: "d".repeat(150) },
  begin: { kind: "completed", report: "ok" },
});

await spawnCase("description-emoji", {
  args: { description: "\u{1F600}".repeat(60) },
  begin: { kind: "completed", report: "ok" },
});

await spawnCase("completed-usage", {
  args: { description: "Usage" },
  begin: {
    kind: "completed",
    report: "usage report",
    usage: { inputTokens: 10, outputTokens: 20, cacheReadTokens: 3, cacheWriteTokens: 4 },
  },
});

// ---------------------------------------------------------------------------
// 结算回执（真实 `completeSubagent`）
// ---------------------------------------------------------------------------
await receiptCase("completed", { report: "  All done.  " });
await receiptCase("completed-empty", { report: "" });
await receiptCase("completed-whitespace", { report: "  \n\t " });
await receiptCase("completed-long", { report: "x".repeat(4000) + "TAIL" });
await receiptCase("completed-long-emoji", { report: "\u{1F600}".repeat(2100) });
await receiptCase("completed-usage", { report: "usage", usage: { inputTokens: 1, outputTokens: 2 } });
await receiptCase("aborted", { status: "aborted" });
await receiptCase("failed", { status: "failed", error: "boom" });
await receiptCase("failed-no-error", { status: "failed" });
await receiptCase("background-completed", { report: "bg body", background: true });
await receiptCase("background-failed", { status: "failed", error: "nope", background: true });

// ---------------------------------------------------------------------------
// 落盘 / 比对
// ---------------------------------------------------------------------------
const fixture = {
  source: {
    module: "dist/agent/runtime.js",
    functions: [
      "validateToolInput (dist/agent/tool-input.js)",
      "formatToolRejection (dist/agent/tool-feedback.js)",
      "AgentRuntime.runSubagentTask",
      "AgentRuntime.subagentStartsLeftNote",
      "AgentRuntime.completeSubagent",
    ],
    stub: "SessionStore.create + AgentRuntime.createSubagentRuntime (模型与会话落盘)",
    normalization: {
      agentId: FIXED_ID,
      startedAt: FIXED_STARTED,
      endedAt: FIXED_ENDED,
      durationMs: FIXED_DURATION,
    },
  },
  cases,
};

const text = `${JSON.stringify(fixture, null, 2)}\n`;

if (process.argv[2] === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(fixtureFile, text, "utf8");
  console.log(`recorded ${cases.length} cases -> ${path.relative(repoRoot, fixtureFile)}`);
} else {
  const existing = await readFile(fixtureFile, "utf8");
  if (existing !== text) {
    console.error("fixture mismatch; rerun with `record` after reviewing the diff");
    process.exit(1);
  }
  console.log(`ok: ${cases.length} cases match ${path.relative(repoRoot, fixtureFile)}`);
}
