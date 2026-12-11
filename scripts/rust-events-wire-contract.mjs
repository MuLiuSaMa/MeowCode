#!/usr/bin/env node
/**
 * MeowEvent **线上层**契约 fixtures（`meowcode-rs/fixtures/events-wire/expected.json`）。
 *
 *   node scripts/rust-events-wire-contract.mjs record   按 emit 点转写样本并录下 JSON.stringify 原文
 *   node scripts/rust-events-wire-contract.mjs check    重跑并与 expected.json 比对
 *
 * 为什么不直接 `import dist/agent/runtime.js`：runtime 要先真跑一个回合才会 emit，
 * 依赖 provider / 网络 / 会话目录，录不出确定性的 fixture。所以这里用**源码转写**：
 * 把 emit 点的对象字面量逐字抄成样本（键序、条件字段与 emit 完全一致），
 * `JSON.stringify` 之后写盘 —— 与 Node 真正出网走的是同一套序列化。
 *
 * 三道自检，缺一条转写就会悄悄漂移：
 * 1) **行号锚点**：每条来源行必须仍包含预期片段（`type: "usage"` / `side: true` …），
 *    源码挪行或改了写法，录制阶段直接报错，而不是等 Rust 侧红；
 * 2) **键序**：每条样本去掉 meta 键后的键序列，必须等于 emit 字面量的顺序
 *    （条件展开只允许整键缺席，不允许换位）；
 * 3) **声明序对照**：`declared` 直接从 `types.ts` 的联合块解析，四个错序事件在
 *    录制阶段就断言「线上序 ≠ 声明序」。
 *
 * 广播层（`src/server/server.ts`）追加的 `traceId` / `seq` / `side`，以及联合之外
 * 的 `plugins_changed` / `workspace_changed`，都按同样方式记录原文。
 */
import { readFile, mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "events-wire");
const fixturePath = path.join(fixturesDir, "expected.json");

const SESSION = "sess-8f1c2a";
const PARENT = "sess-0a7d41";
const TRACE = "trace-4f2a9c";
const WORKSPACE = "D:/work/meow";

// ───────────────────────────── 源码锚点 ─────────────────────────────

/** 读一次源码，按行缓存；行号一律 1-based。 */
const sourceLines = new Map();
async function sourceLine(file) {
  if (!sourceLines.has(file)) {
    const text = await readFile(path.join(repoRoot, file), "utf8");
    sourceLines.set(
      file,
      text.split("\n").map((line) => line.replace(/\r$/, "")),
    );
  }
  return sourceLines.get(file);
}

/** 断言某一行仍包含预期片段：行号漂移时这里先炸，比 Rust 侧逐字节比对更早定位。 */
async function assertAnchor(at, fragment) {
  const [file, lineText] = at.split(":");
  const line = Number(lineText);
  const lines = await sourceLine(file);
  const actual = lines[line - 1] ?? "";
  if (!actual.includes(fragment)) {
    throw new Error(
      `源码锚点失效：${at} 期望包含 ${JSON.stringify(fragment)}\n  实际: ${JSON.stringify(actual)}`,
    );
  }
}

/** 跳过一段字符串字面量（含模板串），返回结束后的下标。 */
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
 * 从 `types.ts` 的联合里解析某个变体对象的顶层键（按声明顺序）。
 * 只认深度 1 的 `名字?:`，嵌套对象类型天然被排除。
 */
function parseDeclaredKeys(source, tag) {
  const anchor = source.indexOf(`type: "${tag}";`);
  if (anchor < 0) throw new Error(`types.ts 里找不到 type: "${tag}"`);
  let i = source.lastIndexOf("{", anchor);
  let depth = 0;
  const keys = [];
  while (i < source.length) {
    const c = source[i];
    if (c === "/" && source[i + 1] === "/") {
      const newline = source.indexOf("\n", i);
      if (newline < 0) break;
      i = newline;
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
    if (c === "{") {
      depth += 1;
      i += 1;
      continue;
    }
    if (c === "}") {
      depth -= 1;
      i += 1;
      if (depth === 0) break;
      continue;
    }
    if (depth === 1) {
      const match = /^([A-Za-z_$][\w$]*)\??\s*:/.exec(source.slice(i));
      if (match) {
        keys.push(match[1]);
        i += match[0].length;
        continue;
      }
    }
    i += 1;
  }
  if (!keys.length) throw new Error(`${tag} 的联合成员没解析出任何键`);
  return keys;
}

// ───────────────────────────── emit 点与键序 ─────────────────────────────

/**
 * 每个 emit 点的真实键序（逐字抄自对象字面量）。
 *
 * `keys` 里带 `?` 的表示「条件展开，可能整体缺席」；缺席时其余键的相对顺序不变，
 * 所以样本校验用 `keys.filter((key) => key in event)` 做子序列比对。
 * `anchors` 是行号锚点：源码挪行或改了写法，录制阶段直接报错。
 */
const ORDERS = {
  "approval/tool": {
    tag: "approval_required",
    at: "src/agent/runtime.ts:1768",
    anchors: [
      ["src/agent/runtime.ts:1714", 'type: "approval_required"'],
      ["src/agent/runtime.ts:1768", "registerApproval({"],
      ["src/agent/runtime.ts:1810", "registerApproval({"],
    ],
    keys: [
      "callId",
      "sessionId",
      "workspace",
      "tool",
      "input",
      "diff?",
      "risk?",
      "stale?",
      "hookReason?",
    ],
  },
  "approval/sandbox": {
    tag: "approval_required",
    at: "src/agent/runtime.ts:1892",
    anchors: [["src/agent/runtime.ts:1892", "registerApproval({"]],
    keys: ["callId", "sessionId", "workspace", "tool", "input", "sandboxEscape"],
  },
  "approval/hook": {
    tag: "approval_required",
    at: "src/agent/runtime.ts:1952",
    anchors: [["src/agent/runtime.ts:1952", "registerApproval({"]],
    keys: [
      "callId",
      "sessionId",
      "tool",
      "input",
      "kind",
      "command",
      "hookEvent",
      "matcher?",
      "source?",
    ],
  },
  "usage/live": {
    tag: "usage",
    at: "src/agent/runtime.ts:1010",
    anchors: [["src/agent/runtime.ts:1010", 'type: "usage"']],
    // `{ type, sessionId, roundId, source, ...usage }`：`...usage` 是 TokenUsage
    keys: [
      "sessionId",
      "roundId",
      "source",
      "inputTokens?",
      "uncachedInputTokens?",
      "outputTokens?",
      "cacheReadTokens?",
      "cacheWriteTokens?",
    ],
  },
  "usage/retracted": {
    tag: "usage",
    at: "src/agent/runtime.ts:1017",
    anchors: [["src/agent/runtime.ts:1017", 'type: "usage"']],
    keys: ["sessionId", "roundId", "retracted"],
  },
  "usage/final": {
    tag: "usage",
    at: "src/agent/runtime.ts:5266",
    anchors: [
      ["src/agent/runtime.ts:5102", 'type: "usage"'],
      ["src/agent/runtime.ts:5266", 'type: "usage"'],
    ],
    keys: [
      "sessionId",
      "roundId",
      "final",
      "source",
      "model",
      "inputTokens",
      "outputTokens",
      "cacheReadTokens?",
      "cacheWriteTokens?",
      "cacheState?",
      "cacheReason?",
    ],
  },
  turn_complete: {
    tag: "turn_complete",
    at: "src/agent/runtime.ts:4018",
    anchors: [["src/agent/runtime.ts:4018", 'type: "turn_complete"']],
    keys: [
      "sessionId",
      "status",
      "turnId",
      "durationMs",
      "endedAt",
      "turnUsage?",
      "files?",
      "checkpointId?",
      "canRewind?",
    ],
  },
  tool_call_progress: {
    tag: "tool_call_progress",
    at: "src/agent/runtime.ts:4958",
    anchors: [["src/agent/runtime.ts:4958", 'type: "tool_call_progress"']],
    keys: ["sessionId", "count", "tool?", "names?", "path?", "chars"],
  },
  plugins_changed: {
    tag: "plugins_changed",
    at: "src/server/server.ts:814",
    anchors: [
      ["src/server/server.ts:814", 'type: "plugins_changed"'],
      ["src/server/server.ts:876", 'type: "plugins_changed"'],
    ],
    keys: [],
    broadcastOnly: true,
  },
  workspace_changed: {
    tag: "workspace_changed",
    at: "src/server/server.ts:963",
    anchors: [["src/server/server.ts:963", 'type: "workspace_changed"']],
    keys: ["sessionId?", "root", "paths", "degraded?"],
    broadcastOnly: true,
  },
};

/** 广播层追加字段的行号（`broadcast` 本体、traceId、side、meta 展开）。 */
const BROADCAST_ANCHORS = [
  ["src/server/server.ts:887", "const broadcast"],
  ["src/server/server.ts:938", "traceId: instance.getTraceId()"],
  ["src/server/server.ts:1214", "side: true"],
  ["src/agent/runtime.ts:6319", "agentId"],
];

const META_KEYS = ["agentId", "parentSessionId", "agentDescription"];
const META = {
  agentId: "agent-9",
  parentSessionId: PARENT,
  agentDescription: "子 Agent 描述",
};

// ───────────────────────────── 样本转写 ─────────────────────────────

const FULL_INPUT = { command: "rm -rf dist", timeout_ms: 120000 };
const RISK_MEDIUM = {
  level: "medium",
  categories: ["system_config"],
  reasons: ["修改系统配置"],
};
const RISK_HIGH = {
  level: "high",
  categories: ["recursive_delete", "publish_deploy"],
  reasons: ["递归删除目录", "发布上线"],
};
const TURN_USAGE = {
  inputTokens: 1200,
  outputTokens: 340,
  cacheReadTokens: 800,
  cacheWriteTokens: 100,
  totalTokens: 1540,
};
const FILE_STAT_1 = { path: "src/中文/文件.ts", added: 10, removed: 2 };
const FILE_STAT_2 = { path: "src/agent/runtime.ts", added: 0, removed: 3 };

/** `runtime.ts:6319` 的 `{ ...event, agentId, parentSessionId, agentDescription }`。 */
function withMeta(event) {
  return { ...event, ...META };
}

/** 样本清单：[名字, 键序表, 事件本体, 额外选项]。 */
function samples() {
  return [
    // ── approval_required：runtime.ts:1768 / 1892 / 1952 ──
    [
      "approval_required/minimal",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-1",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "run_command",
        input: FULL_INPUT,
      },
    ],
    [
      "approval_required/diff",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-1",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "edit_file",
        input: { path: "src/a.ts", old_text: "a", new_text: "b" },
        diff: "--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-a\n+b\n",
      },
    ],
    [
      "approval_required/risk",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-2",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "run_command",
        input: FULL_INPUT,
        risk: RISK_MEDIUM,
      },
    ],
    [
      "approval_required/stale",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-3",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "edit_file",
        input: { path: "src/a.ts" },
        diff: "@@ -1 +1 @@\n-a\n+b\n",
        risk: RISK_HIGH,
        stale: true,
      },
    ],
    [
      "approval_required/hook-reason",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-4",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "run_command",
        input: { command: "pnpm publish" },
        risk: RISK_HIGH,
        hookReason: "PreToolUse 要求人工确认",
      },
    ],
    [
      "approval_required/full",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-5",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "run_command",
        input: FULL_INPUT,
        diff: "@@ -1 +1 @@\n-a\n+b\n",
        risk: RISK_HIGH,
        stale: true,
        hookReason: "PreToolUse 要求人工确认",
      },
      { seq: 42 },
    ],
    [
      "approval_required/full-meta",
      "approval/tool",
      withMeta({
        type: "approval_required",
        callId: "call-5",
        sessionId: PARENT,
        workspace: WORKSPACE,
        tool: "run_command",
        input: FULL_INPUT,
        diff: "@@ -1 +1 @@\n-a\n+b\n",
        risk: RISK_HIGH,
        stale: true,
        hookReason: "PreToolUse 要求人工确认",
      }),
    ],
    [
      "approval_required/meta",
      "approval/tool",
      withMeta({
        type: "approval_required",
        callId: "call-6",
        sessionId: PARENT,
        workspace: WORKSPACE,
        tool: "run_command",
        input: { command: "git status" },
      }),
    ],
    [
      "approval_required/sandbox-escape",
      "approval/sandbox",
      {
        type: "approval_required",
        callId: "call-7:outside",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "run_command",
        input: { command: "pnpm build" },
        sandboxEscape: {
          command: "pnpm build",
          detail: "写入被沙箱拒绝：dist/ 不在可写根内",
        },
      },
    ],
    [
      "approval_required/hook-command",
      "approval/hook",
      {
        type: "approval_required",
        callId: "hook_1f7c",
        sessionId: SESSION,
        tool: "hook",
        input: {},
        kind: "hook",
        command: "prettier --check src",
        hookEvent: "PreToolUse",
      },
    ],
    [
      "approval_required/hook-command-full",
      "approval/hook",
      {
        type: "approval_required",
        callId: "hook_2b8d",
        sessionId: SESSION,
        tool: "hook",
        input: { cwd: WORKSPACE },
        kind: "hook",
        command: "eslint --fix src",
        hookEvent: "PermissionRequest",
        matcher: "run_command",
        source: "settings.json",
      },
    ],
    [
      "approval_required/input-array",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-8",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "multi_edit",
        input: [{ path: "a.ts" }, { path: "b.ts" }],
      },
    ],
    [
      "approval_required/traceId-null",
      "approval/tool",
      {
        type: "approval_required",
        callId: "call-9",
        sessionId: SESSION,
        workspace: WORKSPACE,
        tool: "run_command",
        input: { command: "ls" },
      },
      { traceId: null, seq: 123456 },
    ],

    // ── usage：runtime.ts:1010 / 1017 / 5266 ──
    [
      "usage/live-minimal",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-1",
        source: "chat",
        inputTokens: 1200,
        outputTokens: 340,
      },
    ],
    [
      "usage/live-uncached",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-2",
        source: "chat",
        inputTokens: 1200,
        uncachedInputTokens: 300,
        outputTokens: 340,
      },
    ],
    [
      "usage/live-cache",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-3",
        source: "chat",
        inputTokens: 1200,
        uncachedInputTokens: 300,
        outputTokens: 340,
        cacheReadTokens: 800,
        cacheWriteTokens: 100,
      },
    ],
    [
      "usage/live-full",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-3b",
        source: "chat",
        inputTokens: 1200,
        uncachedInputTokens: 300,
        outputTokens: 340,
        cacheReadTokens: 800,
        cacheWriteTokens: 100,
      },
      { seq: 11 },
    ],
    [
      "usage/live-web-search",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "tool:call-1",
        source: "web_search",
        inputTokens: 640,
        outputTokens: 128,
      },
    ],
    [
      "usage/live-numeric-edge",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-4",
        source: "chat",
        inputTokens: 1e21,
        uncachedInputTokens: 1e-7,
        outputTokens: 9007199254740993,
        cacheReadTokens: 1e20,
        cacheWriteTokens: 0.5,
      },
    ],
    [
      "usage/retracted",
      "usage/retracted",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-5",
        retracted: true,
      },
    ],
    [
      "usage/final-minimal",
      "usage/final",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-6",
        final: true,
        source: "chat",
        model: "claude-sonnet-4",
        inputTokens: 1200,
        outputTokens: 340,
      },
    ],
    [
      "usage/final-cache",
      "usage/final",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-7",
        final: true,
        source: "chat",
        model: "claude-sonnet-4",
        inputTokens: 1200,
        outputTokens: 340,
        cacheReadTokens: 800,
        cacheWriteTokens: 100,
        cacheState: "warm",
        cacheReason: "前缀命中",
      },
    ],
    [
      "usage/final-cache-change",
      "usage/final",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-8",
        final: true,
        source: "chat",
        model: "gpt-5.1",
        inputTokens: 980,
        outputTokens: 210,
        cacheReadTokens: 0,
        cacheState: "evicted",
        cacheReason: "前缀已过期",
      },
    ],
    [
      "usage/meta",
      "usage/live",
      withMeta({
        type: "usage",
        sessionId: PARENT,
        roundId: "round-9",
        source: "chat",
        inputTokens: 512,
        outputTokens: 64,
      }),
    ],
    [
      "usage/traceId-null",
      "usage/live",
      {
        type: "usage",
        sessionId: SESSION,
        roundId: "round-10",
        source: "chat",
        inputTokens: 1,
        outputTokens: 2,
      },
      { traceId: null },
    ],

    // ── turn_complete：runtime.ts:4018 ──
    [
      "turn_complete/minimal",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "completed",
        turnId: "turn-1",
        durationMs: 12345,
        endedAt: "2026-12-05T10:00:00.000Z",
      },
    ],
    [
      "turn_complete/turn-usage",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "completed",
        turnId: "turn-2",
        durationMs: 9876,
        endedAt: "2026-12-05T10:01:00.000Z",
        turnUsage: TURN_USAGE,
      },
    ],
    [
      "turn_complete/files",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "completed",
        turnId: "turn-3",
        durationMs: 4321,
        endedAt: "2026-12-05T10:02:00.000Z",
        files: [FILE_STAT_1],
      },
    ],
    [
      "turn_complete/files-many",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "completed",
        turnId: "turn-3",
        durationMs: 4321,
        endedAt: "2026-12-05T10:02:00.000Z",
        files: [FILE_STAT_1, FILE_STAT_2],
      },
    ],
    [
      "turn_complete/checkpoint",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "aborted",
        turnId: "turn-4",
        durationMs: 1500,
        endedAt: "2026-12-05T10:03:00.000Z",
        checkpointId: "ck-1",
        canRewind: true,
      },
    ],
    [
      "turn_complete/full",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "completed",
        turnId: "turn-5",
        durationMs: 23456,
        endedAt: "2026-12-05T10:04:00.000Z",
        turnUsage: TURN_USAGE,
        files: [FILE_STAT_1, FILE_STAT_2],
        checkpointId: "ck-2",
        canRewind: false,
      },
      { seq: 9007199254740992 },
    ],
    [
      "turn_complete/error",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "error",
        turnId: "turn-6",
        durationMs: 700,
        endedAt: "2026-12-05T10:05:00.000Z",
      },
    ],
    [
      "turn_complete/duration-edge",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "completed",
        turnId: "turn-7",
        durationMs: 1e21,
        endedAt: "2026-12-05T10:06:00.000Z",
      },
    ],
    [
      "turn_complete/meta",
      "turn_complete",
      withMeta({
        type: "turn_complete",
        sessionId: PARENT,
        status: "completed",
        turnId: "turn-8",
        durationMs: 300,
        endedAt: "2026-12-05T10:07:00.000Z",
      }),
    ],
    [
      "turn_complete/traceId-null",
      "turn_complete",
      {
        type: "turn_complete",
        sessionId: SESSION,
        status: "interrupted",
        turnId: "turn-9",
        durationMs: 200,
        endedAt: "2026-12-05T10:08:00.000Z",
      },
      { traceId: null },
    ],

    // ── tool_call_progress：runtime.ts:4958 ──
    [
      "tool_call_progress/minimal",
      "tool_call_progress",
      {
        type: "tool_call_progress",
        sessionId: SESSION,
        count: 0,
        chars: 0,
      },
    ],
    [
      "tool_call_progress/tool",
      "tool_call_progress",
      {
        type: "tool_call_progress",
        sessionId: SESSION,
        count: 1,
        tool: "write_file",
        chars: 42,
      },
    ],
    [
      "tool_call_progress/names",
      "tool_call_progress",
      {
        type: "tool_call_progress",
        sessionId: SESSION,
        count: 2,
        tool: "read_file",
        names: ["read_file", "edit_file"],
        chars: 128,
      },
    ],
    [
      "tool_call_progress/path",
      "tool_call_progress",
      {
        type: "tool_call_progress",
        sessionId: SESSION,
        count: 1,
        tool: "write_file",
        path: "src/agent/runtime.ts",
        chars: 2048,
      },
    ],
    [
      "tool_call_progress/full",
      "tool_call_progress",
      {
        type: "tool_call_progress",
        sessionId: SESSION,
        count: 3,
        tool: "edit_file",
        names: ["edit_file", "edit_file", "read_file"],
        path: "src/中文/文件.ts",
        chars: 9007199254740993,
      },
      { seq: 7 },
    ],
    [
      "tool_call_progress/meta",
      "tool_call_progress",
      withMeta({
        type: "tool_call_progress",
        sessionId: PARENT,
        count: 1,
        tool: "write_file",
        chars: 12,
      }),
    ],
    [
      "tool_call_progress/traceId-null",
      "tool_call_progress",
      {
        type: "tool_call_progress",
        sessionId: SESSION,
        count: 1,
        chars: 1e-7,
      },
      { traceId: null },
    ],

    // ── 联合之外：server.ts:814 / 963 ──
    ["plugins_changed/bare", "plugins_changed", { type: "plugins_changed" }],
    [
      "workspace_changed/no-session",
      "workspace_changed",
      {
        type: "workspace_changed",
        root: WORKSPACE,
        paths: ["src/agent/runtime.ts"],
      },
    ],
    [
      "workspace_changed/session",
      "workspace_changed",
      {
        type: "workspace_changed",
        sessionId: SESSION,
        root: WORKSPACE,
        paths: ["src/a.ts", "src/中文/文件.ts"],
      },
      { seq: 3 },
    ],
    [
      "workspace_changed/degraded",
      "workspace_changed",
      {
        type: "workspace_changed",
        sessionId: SESSION,
        root: WORKSPACE,
        paths: [],
        degraded: true,
      },
    ],
    [
      "workspace_changed/git-only",
      "workspace_changed",
      {
        type: "workspace_changed",
        root: WORKSPACE,
        paths: [],
      },
      { seq: 1024 },
    ],
  ].map(([name, orderKey, event, options]) => ({ name, orderKey, event, options }));
}

// ───────────────────────────── 校验与录制 ─────────────────────────────

/** 去掉 meta 键后的键序列必须与 emit 字面量一致；meta 必须整体落在末尾且按固定顺序。 */
function assertOrder(name, event, spec) {
  const keys = Object.keys(event);
  if (keys[0] !== "type" || event.type !== spec.tag) {
    throw new Error(`${name}: type 必须是第一个键且等于 ${spec.tag}`);
  }
  const body = keys.slice(1).filter((key) => !META_KEYS.includes(key));
  const expected = spec.keys
    .map((key) => key.replace(/\?$/, ""))
    .filter((key) => key in event);
  if (body.join(",") !== expected.join(",")) {
    throw new Error(
      `${name}: 键序与 emit 点 ${spec.at} 不一致\n  线上: ${body.join(",")}\n  期望: ${expected.join(",")}`,
    );
  }
  const metaPresent = META_KEYS.filter((key) => key in event);
  const tail = keys.slice(keys.length - metaPresent.length);
  if (metaPresent.join(",") !== tail.join(",")) {
    throw new Error(
      `${name}: meta 键必须按 ${META_KEYS.join(",")} 的顺序整体追加在末尾\n  实际尾部: ${tail.join(",")}`,
    );
  }
}

/** 四种错序事件：线上序必须与 types.ts 声明序不同（否则说明有人「捋顺」了 emit 代码）。 */
function assertDeclaredDiffers(tag, declared, spec) {
  const wire = spec.keys.map((key) => key.replace(/\?$/, ""));
  if (declared.join(",") === wire.join(",")) {
    throw new Error(`${tag} 的线上序与 types.ts 声明序完全相同，契约失去意义`);
  }
}

async function buildDocument() {
  for (const [at, fragment] of BROADCAST_ANCHORS) await assertAnchor(at, fragment);
  const seenOrderKeys = new Set();
  const cases = [];
  let seqCursor = 1;

  for (const { name, orderKey, event, options = {} } of samples()) {
    const spec = ORDERS[orderKey];
    if (!spec) throw new Error(`${name}: 未知键序表 ${orderKey}`);
    seenOrderKeys.add(orderKey);
    for (const [at, fragment] of spec.anchors) await assertAnchor(at, fragment);
    assertOrder(name, event, spec);

    // 显式 seq（边界值）优先，其余按自然序分配
    const seq = options.seq ?? seqCursor;
    seqCursor += 1;
    const runtime = !spec.broadcastOnly;
    const traceId = runtime ? (options.traceId === undefined ? TRACE : options.traceId) : null;
    const row = {
      name,
      type: spec.tag,
      emit: spec.at,
      runtime,
      seq,
      traceId,
      json: JSON.stringify(event),
      jsonWithSeq: JSON.stringify({ ...event, seq }),
    };
    if (runtime) {
      row.jsonWithFrame = JSON.stringify({ ...event, traceId, seq });
      row.jsonWithSide = JSON.stringify({ ...event, side: true, traceId, seq });
    }
    cases.push(row);
  }

  for (const key of Object.keys(ORDERS)) {
    if (!seenOrderKeys.has(key)) throw new Error(`键序表 ${key} 没有任何样本`);
  }

  const typesSource = await readFile(path.join(repoRoot, "src", "agent", "types.ts"), "utf8");
  const declared = {};
  for (const tag of ["approval_required", "usage", "turn_complete", "tool_call_progress"]) {
    declared[tag] = parseDeclaredKeys(typesSource, tag).filter((key) => key !== "type");
  }
  assertDeclaredDiffers("approval_required", declared.approval_required, ORDERS["approval/tool"]);
  assertDeclaredDiffers("usage", declared.usage, ORDERS["usage/final"]);
  assertDeclaredDiffers("turn_complete", declared.turn_complete, ORDERS.turn_complete);
  assertDeclaredDiffers(
    "tool_call_progress",
    declared.tool_call_progress,
    ORDERS.tool_call_progress,
  );

  const wireOrder = {};
  for (const [key, spec] of Object.entries(ORDERS)) {
    const variant = key.includes("/") ? key.split("/")[1] : "default";
    wireOrder[spec.tag] ??= {};
    wireOrder[spec.tag][variant] = {
      at: spec.at,
      keys: spec.keys.map((field) => field.replace(/\?$/, "")),
    };
  }

  return {
    source: {
      union: "src/agent/types.ts",
      emit: {
        approval_required: [
          "src/agent/runtime.ts:1714",
          "src/agent/runtime.ts:1768",
          "src/agent/runtime.ts:1810",
          "src/agent/runtime.ts:1892",
          "src/agent/runtime.ts:1952",
        ],
        usage: [
          "src/agent/runtime.ts:1010",
          "src/agent/runtime.ts:1017",
          "src/agent/runtime.ts:5102",
          "src/agent/runtime.ts:5266",
        ],
        turn_complete: ["src/agent/runtime.ts:4018"],
        tool_call_progress: ["src/agent/runtime.ts:4958"],
        plugins_changed: ["src/server/server.ts:814", "src/server/server.ts:876"],
        workspace_changed: ["src/server/server.ts:963"],
      },
      broadcast: {
        meta: "src/agent/runtime.ts:6319",
        seq: "src/server/server.ts:887",
        traceId: "src/server/server.ts:938",
        side: "src/server/server.ts:1214",
      },
    },
    declared,
    wireOrder,
    cases,
  };
}

const command = process.argv[2] ?? "record";
const document = await buildDocument();
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(fixturePath, `${JSON.stringify(document)}\n`, "utf8");
  console.log(
    `recorded ${document.cases.length} wire cases to meowcode-rs/fixtures/events-wire/expected.json`,
  );
} else if (command === "check") {
  const existing = JSON.parse(await readFile(fixturePath, "utf8"));
  if (JSON.stringify(existing) !== JSON.stringify(document)) {
    console.error("fixtures 与当前 emit 点不一致，请重新 record");
    process.exitCode = 1;
  } else {
    console.log(`fixtures 与 emit 点一致（${document.cases.length} 用例）`);
  }
} else {
  console.error(`未知命令：${command}（record | check）`);
  process.exitCode = 1;
}