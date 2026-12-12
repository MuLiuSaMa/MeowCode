#!/usr/bin/env node
/**
 * MeowEvent 线上形状的契约 fixtures（`meowcode-rs/fixtures/events/expected.json`）。
 *
 *   npx tsx scripts/rust-events-contract.mjs record   解析 types.ts 并录下 JSON.stringify 原文
 *   npx tsx scripts/rust-events-contract.mjs check    重跑并与 expected.json 比对
 *
 * 为什么从 `src/agent/types.ts` 解析而不是手抄一份清单：变体名字、字段顺序、可选性
 * 本身就是契约，手抄必然漂移。解析结果同时用来断言「样本覆盖了全部变体」与
 * 「样本键序 = TS 声明顺序」，所以样本写错顺序时录制阶段就会炸，而不是等 Rust 侧红。
 *
 * 样本是纯对象字面量：Node 侧的事件就是这些字面量经 `{ ...event, agentId, ... }` /
 * `{ ...event, seq }` 展开后 `JSON.stringify` 出去的结果，这里按同样的写法复刻。
 *
 * @typedef {import("../src/agent/types.js").MeowEvent} MeowEvent
 * @typedef {import("../src/agent/types.js").AgentEventMeta} AgentEventMeta
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const typesPath = path.join(repoRoot, "src", "agent", "types.ts");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "events");
const fixturePath = path.join(fixturesDir, "expected.json");

/** TS 内建/工具类型：出现在字段类型里但不需要 Rust 侧建模。 */
const BUILTIN_TYPES = new Set([
  "Array",
  "Record",
  "Promise",
  "Extract",
  "Omit",
  "Partial",
  "Readonly",
  "Required",
  "Date",
  "Map",
  "Set",
  "Boolean",
  "Number",
  "String",
  "Object",
  "JSON",
]);

/** `SubagentType` 是 `AgentRole` 的历史别名，Rust 侧按 AgentRole 建模。 */
const TYPE_ALIASES = { SubagentType: "AgentRole" };

/** Rust crate（meow-events）已建模的载荷/联合类型；解析出的引用超出这个集合就报错。 */
const MODELLED_TYPES = new Set([
  "AgentProfileId",
  "AgentRole",
  "AskUserQuestion",
  "CacheState",
  "CommandRisk",
  "PlanStep",
  "SessionMode",
  "SubagentStatus",
  "SubagentType",
  "ToolImage",
  "ToolVideoRef",
  "TurnFileChangeStat",
  "TurnStatus",
  "TurnUsageTotals",
  "UsageSource",
  "UsageSummary",
]);

// ───────────────────────────── TS 联合解析 ─────────────────────────────

function skipString(source, index) {
  const quote = source[index];
  let i = index + 1;
  while (i < source.length) {
    const c = source[i];
    if (c === "\\") {
      i += 2;
      continue;
    }
    if (c === quote) return i + 1;
    i++;
  }
  return source.length;
}

/**
 * 扫出 `export type MeowEvent = AgentEventMeta & ( ... );` 里每个成员的字段（按声明顺序）。
 * 只认深度 1 的 `名字?:`，嵌套对象类型（`result: { ... }`、`Array<{ ... }>`）天然被排除。
 */
function parseMeowEventUnion(source) {
  const start = source.indexOf("export type MeowEvent");
  if (start < 0) throw new Error("types.ts 里找不到 export type MeowEvent");
  const open = source.indexOf("(", start);
  if (open < 0) throw new Error("MeowEvent 联合没有起始括号");

  const members = [];
  let braceDepth = 0;
  let memberStart = -1;
  let fields = [];
  let i = open + 1;
  while (i < source.length) {
    const c = source[i];
    if (c === "/" && source[i + 1] === "/") {
      const newline = source.indexOf("\n", i);
      i = newline < 0 ? source.length : newline;
      continue;
    }
    if (c === "/" && source[i + 1] === "*") {
      const end = source.indexOf("*/", i + 2);
      i = end < 0 ? source.length : end + 2;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") {
      i = skipString(source, i);
      continue;
    }
    if (c === ")" && braceDepth === 0) break;
    if (c === "{") {
      braceDepth += 1;
      if (braceDepth === 1) {
        memberStart = i;
        fields = [];
      }
      i += 1;
      continue;
    }
    if (c === "}") {
      braceDepth -= 1;
      if (braceDepth === 0 && memberStart >= 0) {
        const text = source.slice(memberStart, i + 1);
        const typeMatch = /type\s*:\s*"([^"]+)"/.exec(text);
        if (!typeMatch) throw new Error(`成员缺少 type 字面量：${text.slice(0, 80)}`);
        members.push({ type: typeMatch[1], fields, text });
        memberStart = -1;
      }
      i += 1;
      continue;
    }
    if (braceDepth === 1 && /[A-Za-z_$]/.test(c)) {
      const name = /^[A-Za-z_$][\w$]*/.exec(source.slice(i))[0];
      let j = i + name.length;
      while (j < source.length && /\s/.test(source[j])) j += 1;
      let optional = false;
      if (source[j] === "?") {
        optional = true;
        j += 1;
        while (j < source.length && /\s/.test(source[j])) j += 1;
      }
      if (source[j] === ":") {
        fields.push({ name, optional });
        i = j + 1;
        continue;
      }
      i += name.length;
      continue;
    }
    i += 1;
  }
  return members;
}

/** 引用类型要从「去掉注释和字符串」的文本里找，否则注释里的英文单词会被当成类型。 */
function stripCommentsAndStrings(text) {
  let out = "";
  let i = 0;
  while (i < text.length) {
    const c = text[i];
    if (c === "/" && text[i + 1] === "/") {
      const newline = text.indexOf("\n", i);
      i = newline < 0 ? text.length : newline;
      continue;
    }
    if (c === "/" && text[i + 1] === "*") {
      const end = text.indexOf("*/", i + 2);
      i = end < 0 ? text.length : end + 2;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") {
      i = skipString(text, i);
      continue;
    }
    out += c;
    i += 1;
  }
  return out;
}

/** 成员里引用到的载荷类型（大写开头、排除内建），用于断言 Rust 侧没有漏建模。 */
function referencedTypes(members) {
  const found = new Set();
  for (const member of members) {
    const code = stripCommentsAndStrings(member.text);
    for (const match of code.matchAll(/\b([A-Z][A-Za-z0-9_]*)\b/g)) {
      if (!BUILTIN_TYPES.has(match[1])) found.add(match[1]);
    }
  }
  return [...found].sort();
}

// ───────────────────────────── 样本（全字段形态） ─────────────────────────────

const SESSION = "sess-1";

/**
 * 每个变体的「全字段」样本，键序照抄 types.ts 的声明顺序（录制时会断言）。
 * @type {Record<string, Record<string, unknown>>}
 */

/**
 * 真实 emit 点的键序（`src/agent/runtime.ts` 的对象字面量），与 `types.ts` 的声明顺序
 * 不同的变体。样本按这里重排，`meow-events` 的字段顺序也按这里落——线上键序由 emit 点
 * 决定，类型声明只是 TS 的类型层。
 *
 * 这份表由 `scripts/rust-turn-contract.mjs` 录下的真实 runtime 事件校对；
 * 改 emit 点时必须两边一起看。
 */
const EMIT_ORDER = {
  approval_required: [
    "callId",
    "sessionId",
    "workspace",
    "parentSessionId",
    "agentId",
    "agentDescription",
    "tool",
    "input",
    "diff",
    "risk",
    "stale",
    "kind",
    "command",
    "hookEvent",
    "matcher",
    "source",
    "hookReason",
    "sandboxEscape",
  ],
  usage: [
    "sessionId",
    "roundId",
    "final",
    "retracted",
    "source",
    "model",
    "inputTokens",
    "uncachedInputTokens",
    "outputTokens",
    "cacheReadTokens",
    "cacheWriteTokens",
    "cacheState",
    "cacheReason",
  ],
  turn_complete: [
    "sessionId",
    "status",
    "turnId",
    "durationMs",
    "endedAt",
    "turnUsage",
    "files",
    "checkpointId",
    "canRewind",
  ],
  tool_call_progress: ["sessionId", "count", "tool", "names", "path", "chars"],
};

/** Reorder a sample to the real emit order; variants outside the table pass through. */
function reorderForEmit(full, type) {
  const order = EMIT_ORDER[type];
  if (!order) return full;
  const out = { type: full.type };
  for (const key of order) if (key in full) out[key] = full[key];
  for (const key of Object.keys(full)) {
    if (key !== "type" && !order.includes(key)) out[key] = full[key];
  }
  return out;
}

const FULL = {
  "server.connected": { type: "server.connected", version: "1.7.0" },
  git_changed: { type: "git_changed", sessionId: SESSION },
  message_start: {
    type: "message_start",
    sessionId: SESSION,
    queuedId: "queue-1",
    text: "帮我看看这个",
  },
  thinking_delta: { type: "thinking_delta", sessionId: SESSION, delta: "先读源码" },
  assistant_delta: {
    type: "assistant_delta",
    sessionId: SESSION,
    delta: "好的",
    thinkingMs: 1234,
  },
  message_complete: {
    type: "message_complete",
    sessionId: SESSION,
    text: "完整回答",
    reasoning: "推理过程",
    thinkingMs: 1234,
  },
  thinking_complete: { type: "thinking_complete", sessionId: SESSION, thinkingMs: 987 },
  tool_started: {
    type: "tool_started",
    sessionId: SESSION,
    callId: "call-1",
    tool: "run_command",
    input: { command: "ls -la", cwd: "." },
  },
  tool_output: {
    type: "tool_output",
    sessionId: SESSION,
    callId: "call-1",
    output: "total 0",
    truncated: false,
    spilled: "artifacts/call-1.txt",
    images: [{ data: "iVBORw0KGgo=", mimeType: "image/png" }],
    videos: [
      { path: "clips/demo.mp4", mimeType: "video/mp4", name: "demo.mp4", sizeBytes: 1048576 },
    ],
  },
  tool_finished: { type: "tool_finished", sessionId: SESSION, callId: "call-1", ok: true },
  checkpoint_created: {
    type: "checkpoint_created",
    sessionId: SESSION,
    checkpointId: "ck-1",
    turnId: "turn-1",
    hasSnapshot: true,
    label: "回合开始",
  },
  files_rewound: {
    type: "files_rewound",
    sessionId: SESSION,
    checkpointId: "ck-1",
    restored: 3,
    deleted: 1,
  },
  approval_required: {
    type: "approval_required",
    sessionId: SESSION,
    callId: "call-2",
    workspace: "D:\\work\\meow",
    parentSessionId: "parent-2",
    agentId: "agent-2",
    agentDescription: "zi agent shenpi",
    tool: "run_command",
    input: { command: "rm -rf dist" },
    diff: "--- a/dist\n+++ b/dist\n",
    risk: {
      level: "high",
      categories: ["recursive_delete"],
      reasons: ["递归删除目录"],
    },
    stale: true,
    kind: "tool",
    command: "rm -rf dist",
    hookEvent: "PreToolUse",
    matcher: "run_command",
    source: "settings.json",
    hookReason: "需要人工确认",
    sandboxEscape: { command: "pnpm i", detail: "写入被沙箱拒绝" },
  },
  approval_resolved: {
    type: "approval_resolved",
    sessionId: SESSION,
    callId: "call-2",
    approved: false,
    by: "user",
    feedback: "先别删",
  },
  error: { type: "error", sessionId: SESSION, message: "模型请求失败" },
  reconnect: {
    type: "reconnect",
    sessionId: SESSION,
    phase: "started",
    attempt: 1,
    maxAttempts: 3,
    delayMs: 500,
    reason: "timeout",
  },
  learning_progress: {
    type: "learning_progress",
    sessionId: SESSION,
    runId: "sess-1-turn",
    trigger: "turn",
    phase: "observe",
    step: 1,
    total: 5,
    status: "running",
    summary: "观察中",
  },
  ask_user: {
    type: "ask_user",
    sessionId: SESSION,
    callId: "call-3",
    questions: [{ question: "用哪个？", options: ["A", "B"], descriptions: ["方案 A", "方案 B"] }],
  },
  usage: {
    type: "usage",
    sessionId: SESSION,
    roundId: "round-1",
    final: true,
    retracted: false,
    model: "claude-x",
    source: "chat",
    inputTokens: 1200,
    uncachedInputTokens: 300,
    outputTokens: 340,
    cacheReadTokens: 800,
    cacheWriteTokens: 100,
    cacheState: "warm",
    cacheReason: "前缀未变",
  },
  turn_complete: {
    type: "turn_complete",
    sessionId: SESSION,
    status: "completed",
    turnId: "turn-1",
    files: [{ path: "src/a.ts", added: 10, removed: 2 }],
    checkpointId: "ck-1",
    canRewind: true,
    durationMs: 12345,
    endedAt: "2026-12-05T10:00:00.000Z",
    turnUsage: {
      inputTokens: 1200,
      outputTokens: 340,
      cacheReadTokens: 800,
      cacheWriteTokens: 100,
      totalTokens: 1540,
    },
  },
  provider_switched: {
    type: "provider_switched",
    sessionId: SESSION,
    from: "p-openai",
    to: "p-anthropic",
    reason: "429",
  },
  plan_updated: {
    type: "plan_updated",
    sessionId: SESSION,
    steps: [{ title: "读源码", status: "in_progress" }],
    explanation: "先摸清现状",
  },
  session_mode: { type: "session_mode", sessionId: SESSION, mode: "plan" },
  agent_profile: { type: "agent_profile", sessionId: SESSION, profile: "complex" },
  plan_documented: {
    type: "plan_documented",
    sessionId: SESSION,
    path: "plans/2026-12-05.md",
  },
  compaction_started: { type: "compaction_started", sessionId: SESSION },
  compaction_completed: {
    type: "compaction_completed",
    sessionId: SESSION,
    summary: "摘要文本",
  },
  compaction_failed: {
    type: "compaction_failed",
    sessionId: SESSION,
    message: "摘要请求超时",
  },
  compaction_quality: {
    type: "compaction_quality",
    sessionId: SESSION,
    compactionId: "cmp-1",
    baselineCount: 12,
    rereadPaths: ["src/a.ts", "src/b.ts"],
    windowTurns: 3,
  },
  compaction_warmup: {
    type: "compaction_warmup",
    sessionId: SESSION,
    phase: "failed",
    error: "摘要失败",
  },
  session_title: { type: "session_title", sessionId: SESSION, title: "迁移事件协议" },
  file_changed: {
    type: "file_changed",
    sessionId: SESSION,
    callId: "call-4",
    path: "src/a.ts",
    operation: "edit_file",
    added: 10,
    removed: 2,
  },
  tool_call_progress: {
    type: "tool_call_progress",
    sessionId: SESSION,
    count: 2,
    tool: "write_file",
    names: ["write_file", "read_file"],
    chars: 128,
    path: "src/a.ts",
  },
  subagent_started: {
    type: "subagent_started",
    sessionId: SESSION,
    parentSessionId: SESSION,
    agentId: "agent-1",
    callId: "call-5",
    description: "探索源码",
    agentType: "explore",
    background: false,
    prompt: "读 src/agent",
    startedAt: "2026-12-05T09:59:00.000Z",
  },
  subagent_resumed: {
    type: "subagent_resumed",
    sessionId: SESSION,
    parentSessionId: SESSION,
    agentId: "agent-1",
    callId: "call-5",
    description: "探索源码",
    agentType: "explore",
    background: true,
    prompt: "继续读 src/agent",
    startedAt: "2026-12-05T09:59:00.000Z",
  },
  subagent_completed: {
    type: "subagent_completed",
    sessionId: SESSION,
    parentSessionId: SESSION,
    agentId: "agent-1",
    callId: "call-5",
    description: "探索源码",
    agentType: "explore",
    background: true,
    status: "completed",
    error: "无",
    report: "最终报告",
    endedAt: "2026-12-05T10:00:00.000Z",
    durationMs: 4321,
    usage: {
      inputTokens: 10,
      outputTokens: 20,
      cacheReadTokens: 30,
      cacheWriteTokens: 40,
    },
  },
  job_exited: {
    type: "job_exited",
    sessionId: SESSION,
    jobId: "job-1",
    command: "pnpm dev",
    code: 0,
    tail: "done",
  },
  subagent_steer_queued: {
    type: "subagent_steer_queued",
    sessionId: SESSION,
    steerId: "steer-1",
    text: "顺便看下测试",
  },
  subagent_steer_delivered: {
    type: "subagent_steer_delivered",
    sessionId: SESSION,
    steerId: "steer-1",
    text: "顺便看下测试",
  },
  subagent_steer_dropped: {
    type: "subagent_steer_dropped",
    sessionId: SESSION,
    steerId: "steer-1",
    text: "顺便看下测试",
    reason: "completed",
  },
  workflow_admitted: {
    type: "workflow_admitted",
    sessionId: SESSION,
    tier: "T1",
    taskShape: "多文件重构",
    lanes: [
      { id: "lane-1", objective: "迁移事件", status: "running", dependsOn: [] },
      { id: "lane-2", objective: "补契约", status: "pending", dependsOn: ["lane-1"] },
    ],
  },
  workflow_gate: {
    type: "workflow_gate",
    sessionId: SESSION,
    laneId: "lane-1",
    gate: "G5",
    verdict: "pass",
    agentId: "agent-1",
    message: "评审通过",
  },
  workflow_roadmap: {
    type: "workflow_roadmap",
    sessionId: SESSION,
    tier: "T1",
    completed: false,
    // gates 故意用非字典序：线上是插入序，用 BTreeMap 会在这里露馅
    lanes: [
      {
        id: "lane-1",
        objective: "迁移事件",
        status: "running",
        gates: { G5: "fail", G4: "pass" },
        repairCount: 2,
      },
    ],
  },
  child_result: {
    type: "child_result",
    sessionId: SESSION,
    agentId: "agent-2",
    callId: "call-6",
    role: "implementer",
    result: {
      status: "ok",
      valid: true,
      invalidReason: "无",
      summary: "完成",
      filesChangedCount: 3,
      commandsCount: 2,
      criticalFindings: 0,
    },
  },
};

// 就地重排：后续所有 structuredClone(FULL[...])
// 都要吃到真实 emit 顺序。
for (const key of Object.keys(FULL)) {
  FULL[key] = reorderForEmit(FULL[key], FULL[key].type);
}


/** 顶层可选字段之外的嵌套可选字段：最小形态里也要拿掉。 */
function stripNestedOptionals(type, event) {
  const clone = structuredClone(event);
  if (type === "ask_user") {
    for (const question of clone.questions ?? []) delete question.descriptions;
  }
  if (type === "child_result") {
    delete clone.result?.invalidReason;
  }
  return clone;
}

/** 按 `a.b[0].c` 形式的路径写值（数组下标用方括号）。 */
function setPath(root, pathText, value) {
  const segments = [...pathText.matchAll(/([^.[\]]+)|\[(\d+)\]/g)].map((match) =>
    match[1] !== undefined ? match[1] : Number(match[2]),
  );
  let cursor = root;
  for (const key of segments.slice(0, -1)) cursor = cursor[key];
  cursor[segments[segments.length - 1]] = value;
}

// ───────────────────────────── 用例构造 ─────────────────────────────

/** 数值边界：JS 侧就是这些字面量，Rust 侧必须写出同样的文本。 */
const NUMERIC_EDGES = [
  0,
  -0,
  -1,
  0.5,
  -1.5,
  1e21,
  1e-7,
  1e20,
  9007199254740993,
  12345678901234567890,
  1.7976931348623157e308,
  5e-324,
];

/** 字符串边界：转义规则（控制字符 / 引号 / 反斜杠 / 不转义的 U+2028）都要对上。 */
const STRING_EDGES = [
  "",
  " ",
  "中文与 emoji 😀",
  'quote" back\\slash',
  "tab\tnewline\n",
  "\u0001\u001f",
  "a\u2028b\u2029c",
  "x".repeat(300),
  "C:\\Users\\MuLiu\\文件.ts",
  "\u007f DEL",
];

/** `input: unknown` 的各种 JSON 形态。 */
const UNKNOWN_INPUTS = [
  null,
  "字符串",
  42,
  -1.5,
  true,
  false,
  [],
  [1, 2],
  [[1], [{ a: 1 }]],
  {},
  { a: 1 },
  { "": "" },
  { 中文键: "值" },
  // undefined 键在 JSON.stringify 里直接消失（不是 null）
  { a: undefined, b: 1 },
  { n: 1e21, m: -0, k: 1e-7 },
  { deep: { a: { b: { c: [1, { d: null }] } } } },
  '含"引号"与\\反斜杠\n换行\t制表',
  { s: "😀", t: "\u2028" },
];

/** 数值边界打到哪些字段上（字段名 + 所在变体 + 写入函数）。 */
const NUMERIC_TARGETS = [
  {
    type: "assistant_delta",
    field: "thinkingMs",
    apply: (event, value) => {
      event.thinkingMs = value;
    },
  },
  {
    type: "thinking_complete",
    field: "thinkingMs",
    apply: (event, value) => {
      event.thinkingMs = value;
    },
  },
  {
    type: "turn_complete",
    field: "durationMs",
    apply: (event, value) => {
      event.durationMs = value;
    },
  },
  {
    type: "usage",
    field: "inputTokens",
    apply: (event, value) => {
      event.inputTokens = value;
    },
  },
  {
    type: "tool_call_progress",
    field: "chars",
    apply: (event, value) => {
      event.chars = value;
    },
  },
  {
    type: "file_changed",
    field: "added",
    apply: (event, value) => {
      event.added = value;
    },
  },
  {
    type: "job_exited",
    field: "code",
    apply: (event, value) => {
      event.code = value;
    },
  },
  {
    type: "subagent_completed",
    field: "durationMs",
    apply: (event, value) => {
      event.durationMs = value;
    },
  },
  {
    type: "files_rewound",
    field: "restored",
    apply: (event, value) => {
      event.restored = value;
    },
  },
  {
    type: "compaction_quality",
    field: "baselineCount",
    apply: (event, value) => {
      event.baselineCount = value;
    },
  },
  {
    type: "tool_output",
    field: "videos[0].sizeBytes",
    apply: (event, value) => {
      event.videos[0].sizeBytes = value;
    },
  },
  {
    type: "workflow_roadmap",
    field: "lanes[0].repairCount",
    apply: (event, value) => {
      event.lanes[0].repairCount = value;
    },
  },
];

/** 字符串边界打到哪些字段上。 */
const STRING_TARGETS = [
  {
    type: "assistant_delta",
    field: "delta",
    apply: (event, value) => {
      event.delta = value;
    },
  },
  {
    type: "tool_output",
    field: "output",
    apply: (event, value) => {
      event.output = value;
    },
  },
  {
    type: "session_title",
    field: "title",
    apply: (event, value) => {
      event.title = value;
    },
  },
  {
    type: "file_changed",
    field: "path",
    apply: (event, value) => {
      event.path = value;
    },
  },
  {
    type: "ask_user",
    field: "questions[0].question",
    apply: (event, value) => {
      event.questions[0].question = value;
    },
  },
  {
    type: "workflow_roadmap",
    field: "lanes[0].gates",
    apply: (event, value) => {
      event.lanes[0].gates = { [value]: "pass" };
    },
  },
];

/** 数组为空 / 单项 / 多项。 */
const ARRAY_CASES = [
  { type: "tool_output", field: "images", values: [[], [{ data: "A", mimeType: "image/png" }]] },
  {
    type: "tool_output",
    field: "videos",
    values: [
      [],
      [{ path: "a.mp4", mimeType: "video/mp4", name: "a.mp4", sizeBytes: 1 }],
      [
        { path: "a.mp4", mimeType: "video/mp4", name: "a.mp4", sizeBytes: 1 },
        { path: "b.webm", mimeType: "video/webm", name: "b.webm", sizeBytes: 2 },
      ],
    ],
  },
  { type: "turn_complete", field: "files", values: [[], [{ path: "a", added: 1, removed: 0 }]] },
  {
    type: "turn_complete",
    field: "files",
    values: [
      [
        { path: "a", added: 1, removed: 0 },
        { path: "b", added: 0, removed: 3 },
      ],
    ],
  },
  { type: "ask_user", field: "questions", values: [[], [{ question: "Q", options: [] }]] },
  {
    type: "ask_user",
    field: "questions",
    values: [
      [
        { question: "Q1", options: ["a"], descriptions: ["A"] },
        { question: "Q2", options: ["b", "c"] },
      ],
    ],
  },
  { type: "plan_updated", field: "steps", values: [[], [{ title: "T", status: "completed" }]] },
  { type: "tool_call_progress", field: "names", values: [[], ["read_file"]] },
  { type: "compaction_quality", field: "rereadPaths", values: [[], ["a", "b", "c"]] },
  { type: "workflow_admitted", field: "lanes", values: [[], [{ id: "l", objective: "o", status: "s", dependsOn: ["x"] }]] },
  { type: "workflow_roadmap", field: "lanes", values: [[], [{ id: "l", objective: "o", status: "s", gates: {}, repairCount: 0 }]] },
  { type: "approval_required", field: "risk.categories", values: [[], ["env_dump", "remote_exec"]] },
  { type: "approval_required", field: "risk.reasons", values: [[], ["理由一", "理由二"]] },
  { type: "ask_user", field: "questions[0].descriptions", values: [[], ["只有一条"]] },
];

function buildCases(members) {
  const cases = [];
  const byType = new Map(members.map((member) => [member.type, member]));

  const push = (name, variant, event, seq) => {
    const json = JSON.stringify(event);
    const jsonWithSeq = JSON.stringify({ ...event, seq: seq ?? cases.length + 1 });
    cases.push({
      name,
      variant,
      shape: name.split("/")[1] ?? "custom",
      seq: seq ?? cases.length + 1,
      json,
      jsonWithSeq,
    });
  };

  for (const member of members) {
    const full = reorderForEmit(FULL[member.type], member.type);
    if (!full) throw new Error(`缺少 ${member.type} 的全字段样本`);

    // 断言：样本键序与 TS 声明顺序完全一致（type 在最前）
    const declared = EMIT_ORDER[member.type]
      ? ["type", ...EMIT_ORDER[member.type]]
      : member.fields.map((field) => field.name);
    const actual = Object.keys(full);
    if (declared.join(",") !== actual.join(",")) {
      throw new Error(
        `${member.type} 样本键序与 types.ts 不一致\n  声明: ${declared.join(",")}\n  样本: ${actual.join(",")}`,
      );
    }

    const optionals = member.fields.filter((field) => field.optional).map((field) => field.name);

    // 最小形态：只留必填字段（嵌套可选也拿掉）
    const minimal = stripNestedOptionals(member.type, full);
    for (const field of optionals) delete minimal[field];
    push(`${member.type}/minimal`, member.type, minimal);
    push(`${member.type}/full`, member.type, structuredClone(full));
    // 带 meta：runtime.ts 的 `{ ...event, agentId, parentSessionId, agentDescription }`
    push(`${member.type}/meta`, member.type, {
      ...structuredClone(full),
      agentId: "agent-9",
      parentSessionId: "parent-9",
      agentDescription: "子 Agent 描述",
    });
    // 最小形态 + meta：变体自己声明的 agentId / parentSessionId 缺省时，meta 只能追加在末尾
    push(`${member.type}/meta-minimal`, member.type, {
      ...structuredClone(minimal),
      agentId: "agent-9",
      parentSessionId: "parent-9",
      agentDescription: "子 Agent 描述",
    });

    // 可选字段的缺省组合：只带一个 / 只缺一个
    for (const field of optionals) {
      const only = structuredClone(full);
      for (const other of optionals) if (other !== field) delete only[other];
      push(`${member.type}/only-${field}`, member.type, only);
    }
    if (optionals.length >= 2) {
      for (const field of optionals) {
        const allBut = structuredClone(full);
        delete allBut[field];
        push(`${member.type}/all-but-${field}`, member.type, allBut);
      }
    }
  }

  // input: unknown 的形态矩阵
  for (const type of ["tool_started", "approval_required"]) {
    for (const [index, input] of UNKNOWN_INPUTS.entries()) {
      const event = structuredClone(FULL[type]);
      event.input = input;
      push(`${type}/input-${index}`, type, event);
    }
  }

  // 数值边界
  for (const target of NUMERIC_TARGETS) {
    for (const [index, value] of NUMERIC_EDGES.entries()) {
      const event = structuredClone(FULL[target.type]);
      target.apply(event, value);
      push(`${target.type}/num-${target.field}-${index}`, target.type, event);
    }
  }

  // job_exited.code 的 null 形态（number | null，恒定出现）
  {
    const event = structuredClone(FULL.job_exited);
    event.code = null;
    push("job_exited/code-null", "job_exited", event);
  }

  // 字符串边界
  for (const target of STRING_TARGETS) {
    for (const [index, value] of STRING_EDGES.entries()) {
      const event = structuredClone(FULL[target.type]);
      target.apply(event, value);
      push(`${target.type}/str-${target.field}-${index}`, target.type, event);
    }
  }

  // 数组空 / 单 / 多
  for (const target of ARRAY_CASES) {
    for (const [index, value] of target.values.entries()) {
      const event = structuredClone(FULL[target.type]);
      setPath(event, target.field, value);
      push(`${target.type}/arr-${target.field}-${index}`, target.type, event);
    }
  }

  // meta 的各种缺省 / 空串 / 覆盖形态
  const META_TARGETS = ["tool_started", "subagent_started", "workflow_gate", "child_result"];
  for (const type of META_TARGETS) {
    const base = structuredClone(FULL[type]);
    push(`${type}/meta-agentId-only`, type, { ...base, agentId: "agent-9" });
    push(`${type}/meta-parentSessionId-only`, type, { ...base, parentSessionId: "parent-9" });
    push(`${type}/meta-agentDescription-only`, type, { ...base, agentDescription: "描述" });
    push(`${type}/meta-empty-strings`, type, {
      ...base,
      agentId: "",
      parentSessionId: "",
      agentDescription: "",
    });
    // 覆盖语义：变体自己声明了 agentId / parentSessionId 时，meta 的值原地覆盖
    push(`${type}/meta-override`, type, {
      ...base,
      agentId: "override-agent",
      parentSessionId: "override-parent",
      agentDescription: "override-desc",
    });
  }

  // seq 边界：{ ...event, seq } 里 seq 是 JS number
  for (const seq of [1, 2, 42, 123456, 9007199254740992]) {
    push(`tool_started/seq-${seq}`, "tool_started", structuredClone(FULL.tool_started), seq);
  }

  // 未在样本里出现的变体直接报错（防止 types.ts 加了变体而样本没跟上）
  for (const type of Object.keys(FULL)) {
    if (!byType.has(type)) throw new Error(`样本里的 ${type} 已不在 types.ts 的联合中`);
  }

  return cases;
}

function buildManifest(members) {
  return members.map((member) => {
    const field = member.fields.find((candidate) => candidate.name === "sessionId");
    return {
      type: member.type,
      hasSessionId: Boolean(field),
      sessionIdRequired: Boolean(field) && !field.optional,
    };
  });
}

// ───────────────────────────── 主流程 ─────────────────────────────

const source = await readFile(typesPath, "utf8");
const members = parseMeowEventUnion(source);
const referenced = referencedTypes(members);
for (const name of referenced) {
  const target = TYPE_ALIASES[name] ?? name;
  if (!MODELLED_TYPES.has(target)) {
    throw new Error(`types.ts 的 MeowEvent 引用了 Rust 侧未建模的类型：${name}`);
  }
}

const cases = buildCases(members);
const document = {
  source: "src/agent/types.ts",
  variantCount: members.length,
  referencedTypes: referenced,
  manifest: buildManifest(members),
  cases,
};

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(fixturePath, `${JSON.stringify(document)}\n`, "utf8");
  console.log(
    `recorded ${cases.length} event cases / ${members.length} variants to meowcode-rs/fixtures/events/expected.json`,
  );
  console.log(`referenced payload types: ${referenced.join(", ")}`);
} else if (command === "check") {
  const existing = JSON.parse(await readFile(fixturePath, "utf8"));
  const before = JSON.stringify(existing);
  const after = JSON.stringify(document);
  if (before !== after) {
    console.error("fixtures 与当前 types.ts 不一致，请重新 record");
    process.exitCode = 1;
  } else {
    console.log(`fixtures 与 types.ts 一致（${cases.length} 用例 / ${members.length} 变体）`);
  }
} else {
  console.error(`未知命令：${command}（record | check）`);
  process.exitCode = 1;
}
