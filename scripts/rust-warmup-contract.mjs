#!/usr/bin/env node
/**
 * 后台预热压缩的契约（`meowcode-rs/fixtures/warmup/`）。
 *
 *   node scripts/rust-warmup-contract.mjs record   起真实 `AgentRuntime`，用假 aux provider
 *                                                  （桩掉 `fetch`，不发真实模型请求）跑矩阵，
 *                                                  把每一步的预热事件 / 摘要请求 / rapid-refill
 *                                                  提醒 / 采纳结果落盘
 *   node scripts/rust-warmup-contract.mjs check    重跑矩阵并与已录制的 fixture 逐字节比对
 *
 * 这一层钉的是「预热真的接进了回合循环」：`maybeStartCompactionWarmup`
 * （`runtime.ts:8073`）的闸门、熔断、冷却、取消点、事件 payload，以及消费端
 * `takeReadyWarmup` 的返回值。
 *
 * 录制口径：
 * - 主请求由 `runtime.prompt()` 真实驱动，usage 由桩回放的 SSE 给定；
 * - 预热摘要请求按 URL 分流（aux provider 用独立 baseUrl），响应由每步的脚本队列提供；
 * - 时钟脚本化：`advance` 步推进 `Date.now()`（熔断冷却按墙钟判）；
 * - 事件只录 `compaction_warmup`（键序与 payload 逐字节），每一步单独一段；
 * - 摘要请求录 URL / 字节数；`recordBody` 用例额外录全文（其余大历史用例只比字节数）。
 *
 * 已知取舍：
 * - 「预热还在生成时中止 / 关会话」在 Node 里是挂起的 fetch 被 abort；Rust 侧的生成是
 *   回合内 await 的，同一组可观测结果（只发 started、不发终态事件、槽位作废）用
 *   「请求期间 aborted」建模，事件与请求条数逐字节一致；
 * - `closeSession` 结束进程后没有后续可观测步骤，不单独成例（与 abort 走同一条
 *   `cancelWarmupCompaction`）。
 *
 * 录制前提：先 `pnpm build:agent`（`dist/agent/runtime.js` 是构建产物）。
 */
import crypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "warmup");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");

/** 真实墙钟：脚本化时钟只影响运行时（轮询超时必须用它）。 */
const REAL_DATE = Date;
const BASE_MS = REAL_DATE.parse("2026-01-01T00:00:00.000Z");
/** 脚本化时钟偏移：`advance` 步累加。 */
let clockOffset = 0;

/** `data: {…}\n\n` 序列拼接；最后一帧 `[DONE]`。 */
function sse(frames) {
  return frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
}

function mainFrames(text) {
  return [
    { choices: [{ delta: { role: "assistant", content: text } }] },
    { choices: [{ delta: {}, finish_reason: "stop" }] },
  ];
}

function summaryFrames(text) {
  return [
    { choices: [{ delta: { role: "assistant", content: text } }] },
    { choices: [{ delta: {}, finish_reason: "stop" }] },
  ];
}

/** 定宽填充文本：`<label>-xxxxx…`，Node 与 Rust 两侧按同一算法展开。 */
function filler(label, chars) {
  const head = `${label} `;
  return head + "x".repeat(Math.max(0, chars - head.length));
}

/** 会话历史的紧凑描述：展开后就是 `appendMessage` 的入参。 */
function expandHistory(spec) {
  return spec.map((item) =>
    item.raw ? item.raw : { role: item.role, content: filler(item.label, item.chars) },
  );
}

/** `commitCompaction` 的衔接语：Rust 的 `commit` 自己会写，录额外 note 时要排掉。 */
const CONTINUE_NOTE =
  "Runtime context: the conversation was compacted into the handoff summary above. Continue the work seamlessly — do not recap finished steps, do not re-read files the summary already covers, and do not stop early.";

/**
 * 一条历史的主体按保留预算反推：每条约 0.6×预算 token（≈ chars/4），
 * 两条加起来超过预算 → `recentKeptMessages` 只留最后一条，前缀长度 ≥ 1。
 */
function historySpecFor(window) {
  const budget = Math.max(2000, Math.min(20000, Math.floor(window * 0.2)));
  const chars = Math.max(64, Math.floor(budget * 4 * 0.6));
  return [
    { role: "user", label: "seed-u", chars },
    { role: "assistant", label: "seed-a", chars },
  ];
}

// ---------------------------------------------------------------------------
// 用例矩阵
// ---------------------------------------------------------------------------

const cases = [];

/** 软阈值（`compactionTriggerTokens`）在这里重算，用例点围绕它取。 */
function triggerFor(window, maxTokens, ratio) {
  const ratioThreshold = Math.floor(window * ratio);
  const outputReserve = Math.min(maxTokens ?? 8192, 21000);
  const headroom = Math.max(Math.floor(window * 0.15), window >= 32000 ? 16000 : 0);
  const room = window - Math.max(outputReserve, headroom);
  return room > 0 ? Math.min(ratioThreshold, room) : ratioThreshold;
}

function provider(window, maxTokens) {
  return {
    id: "p",
    name: "P",
    protocol: "openai-chat-completions",
    baseUrl: "http://main.local/v1",
    apiKey: "contract-key",
    model: "m",
    ...(window === undefined ? {} : { contextWindow: window }),
    ...(maxTokens === undefined ? {} : { maxTokens }),
  };
}

function auxProvider(window, maxTokens) {
  return {
    id: "aux",
    name: "AUX",
    protocol: "openai-chat-completions",
    baseUrl: "http://aux.local/v1",
    apiKey: "aux-key",
    model: "am",
    ...(window === undefined ? {} : { contextWindow: window }),
    ...(maxTokens === undefined ? {} : { maxTokens }),
  };
}

function C(name, spec) {
  cases.push({ name, ...spec });
}

const usage = (input, warmup, extra = {}) => ({ op: "usage", input, warmup, ...extra });
const advance = (ms) => ({ op: "advance", ms });
const cancel = (via) => ({ op: "cancel", via });
const take = () => ({ op: "take" });
const compact = (summary) => ({ op: "compact", summary });
const newSession = () => ({ op: "new-session" });

// ---- 阈值矩阵：窗口 × 预留口径 × 边界点 ----
const THRESHOLD_FAMILIES = [
  // [tag, window, maxTokens]
  ["w200k", 200000, 8192],
  ["w100k", 100000, 21000],
  ["w64k", 64000, 32000],
  ["w48k", 48000, 12000],
  ["w32k", 32000, 21000],
  ["w32768", 32768, undefined],
  ["w16k", 16000, 4096],
  ["w8k", 8000, 2048],
  ["w1m", 1000000, undefined],
];

for (const [tag, window, maxTokens] of THRESHOLD_FAMILIES) {
  const trigger = triggerFor(window, maxTokens, 0.8);
  // 软阈值 ±1（含纯比值与预留主导两种口径）、85% 区间、95% 总量硬闸 ±1、满窗与 0。
  const ceiling95 = Math.ceil(window * 0.95);
  const points = [
    trigger - 1,
    trigger,
    trigger + 1,
    Math.floor(window * 0.85),
    ceiling95 - 1,
    ceiling95,
    window,
    0,
  ];
  const seen = new Set();
  for (const input of points) {
    if (input < 0 || seen.has(input)) continue;
    seen.add(input);
    const label = input === 0 ? "zero" : input === trigger ? "at" : input < trigger ? "below" : "above";
    C(`threshold-${tag}-${label}-${input}`, {
      provider: provider(window, maxTokens),
      auxProvider: auxProvider(window, maxTokens),
      historySpec: historySpecFor(window),
      steps: [usage(input, { kind: "summary", text: "WARM" })],
    });
  }
}

// 没有窗口 / 窗口为 0：闸门第一条就短路（不读用量、不发请求）。
C("window-missing", {
  provider: provider(undefined, 8192),
  auxProvider: auxProvider(undefined, 8192),
  historySpec: historySpecFor(200000),
  steps: [usage(150000, { kind: "summary", text: "WARM" })],
});
C("window-zero", {
  provider: provider(0, 8192),
  auxProvider: auxProvider(0, 8192),
  historySpec: historySpecFor(200000),
  steps: [usage(150000, { kind: "summary", text: "WARM" })],
});
// 历史全在逐字保留预算内：没有可摘要的旧前缀，不预热。
C("no-summarizable-history", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: [{ role: "user", label: "tiny-u", chars: 64 }],
  steps: [usage(165000, { kind: "summary", text: "WARM" })],
});

// ---- 槽位生命周期与事件 payload ----
C("slot-ready-blocks-next-start", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "summary", text: "WARM" }, { prompt: "do it", response: "r1" }),
    usage(165000, { kind: "summary", text: "SECOND" }, { prompt: "again", response: "r2" }),
    take(),
    take(),
  ],
});

C("slot-failed-blocks-until-cancel", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "error", status: 401, body: "no aux key" }, { prompt: "do it", response: "r1" }),
    usage(165000, { kind: "summary", text: "BLOCKED" }, { prompt: "again", response: "r2" }),
    cancel("abort"),
    usage(165000, { kind: "summary", text: "WARM-AFTER-CANCEL" }, { prompt: "third", response: "r3" }),
    take(),
  ],
});

C("failure-cooldown-and-probe-recovery", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "error", status: 401, body: "down-1" }, { prompt: "a", response: "a1" }),
    cancel("abort"),
    usage(165000, { kind: "error", status: 401, body: "down-2" }, { prompt: "b", response: "b1" }),
    cancel("abort"),
    usage(165000, { kind: "summary", text: "COOLDOWN" }, { prompt: "c", response: "c1" }),
    advance(599999),
    usage(165000, { kind: "summary", text: "COOLDOWN" }, { prompt: "d", response: "d1" }),
    advance(1),
    usage(165000, { kind: "error", status: 401, body: "probe-fail" }, { prompt: "e", response: "e1" }),
    cancel("abort"),
    usage(165000, { kind: "summary", text: "COOLDOWN" }, { prompt: "f", response: "f1" }),
    advance(600000),
    usage(165000, { kind: "summary", text: "PROBE-OK" }, { prompt: "g", response: "g1" }),
    take(),
  ],
});

// ---- 取消点 ----
C("cancel-on-abort-with-ready-slot", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "summary", text: "WARM" }, { prompt: "do it", response: "r1" }),
    cancel("abort"),
    usage(165000, { kind: "summary", text: "AFTER-ABORT" }, { prompt: "again", response: "r2" }),
    take(),
  ],
});

C("abort-during-warmup-request", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "hang" }, { prompt: "do it", response: "r1", abortAfterStart: true }),
    usage(165000, { kind: "summary", text: "NEXT-TURN" }, { prompt: "again", response: "r2" }),
    take(),
  ],
});

C("cancel-on-set-model", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "summary", text: "WARM" }, { prompt: "do it", response: "r1" }),
    cancel("set-model"),
    usage(165000, { kind: "summary", text: "AFTER-SET-MODEL" }, { prompt: "again", response: "r2" }),
    take(),
  ],
});

// 手动压缩的摘要请求在 Node 里走 `auxProvider() ?? provider`；Rust 的 `perform` 还没接
// 辅助 provider（属于别的批次），所以这两个带压缩步骤的用例不配置 aux，让两侧都发主段。
C("cancel-on-compaction-start", {
  provider: provider(200000, 8192),
  auxProvider: null,
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "summary", text: "WARM" }, { prompt: "do it", response: "r1" }),
    compact("MANUAL-SUMMARY"),
    take(),
    usage(165000, { kind: "summary", text: "AFTER-COMPACT" }, { prompt: "again", response: "r2" }),
    take(),
  ],
});

C("cancel-on-new-session-resets-cooldown", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "error", status: 401, body: "down-1" }, { prompt: "a", response: "a1" }),
    cancel("abort"),
    usage(165000, { kind: "error", status: 401, body: "down-2" }, { prompt: "b", response: "b1" }),
    cancel("abort"),
    newSession(),
    usage(165000, { kind: "summary", text: "NEW-SESSION-WARM" }, { prompt: "c", response: "c1" }),
    take(),
  ],
});

// ---- rapid-refill（刚压完又冲回阈值） ----
C("rapid-refill-notes-then-recovers", {
  provider: provider(200000, 8192),
  auxProvider: null,
  // 压缩前碰过文件（write_file + tool 结果）：`commitCompaction` 才会落 `lastCompactionAt`。
  historySpec: [
    ...historySpecFor(200000),
    {
      raw: {
        role: "assistant",
        content: null,
        tool_calls: [
          {
            id: "call-seed",
            type: "function",
            function: {
              name: "write_file",
              arguments: JSON.stringify({ path: "a.txt", content: "hello" }),
            },
          },
        ],
      },
    },
    { raw: { role: "tool", content: "written", tool_call_id: "call-seed", name: "write_file" } },
  ],
  steps: [
    compact("MANUAL-SUMMARY"),
    usage(165000, { kind: "summary", text: "REFILL-1" }, { prompt: "a", response: "a1" }),
    usage(165000, { kind: "summary", text: "REFILL-2" }, { prompt: "b", response: "b1" }),
    usage(165000, { kind: "summary", text: "REFILL-3" }, { prompt: "c", response: "c1" }),
    advance(179999),
    usage(165000, { kind: "summary", text: "REFILL-4" }, { prompt: "d", response: "d1" }),
    advance(1),
    usage(165000, { kind: "summary", text: "AFTER-WINDOW" }, { prompt: "e", response: "e1" }),
    take(),
  ],
});

// ---- 消费者：一次性采纳与再次预热 ----
C("take-then-prewarm-again", {
  provider: provider(200000, 8192),
  auxProvider: auxProvider(200000, 8192),
  historySpec: historySpecFor(200000),
  steps: [
    usage(165000, { kind: "summary", text: "FIRST" }, { prompt: "do it", response: "r1" }),
    take(),
    take(),
    usage(165000, { kind: "summary", text: "SECOND" }, { prompt: "again", response: "r2" }),
    take(),
  ],
});

// ---- 辅助 provider 路由与失败路径（小窗口，录完整请求体） ----
C("aux-provider-used", {
  provider: provider(16000, 4096),
  auxProvider: auxProvider(16000, 4096),
  historySpec: historySpecFor(16000),
  recordBody: true,
  steps: [usage(13000, { kind: "summary", text: "AUX-WARM" })],
});
C("aux-fallback-main", {
  provider: provider(16000, 4096),
  auxProvider: null,
  historySpec: historySpecFor(16000),
  recordBody: true,
  steps: [usage(13000, { kind: "summary", text: "MAIN-WARM" })],
});
C("reuse-reject-falls-back", {
  provider: provider(16000, 4096),
  auxProvider: auxProvider(16000, 4096),
  historySpec: historySpecFor(16000),
  recordBody: true,
  steps: [
    usage(13000, {
      kind: "reuse-reject",
      text: "FALLBACK-WARM",
      status: 400,
      body: '{"error":{"message":"unknown parameter: cache_control"}}',
    }),
  ],
});
C("empty-summary-fails", {
  provider: provider(16000, 4096),
  auxProvider: auxProvider(16000, 4096),
  historySpec: historySpecFor(16000),
  recordBody: true,
  steps: [usage(13000, { kind: "empty" })],
});
C("request-error-fails", {
  provider: provider(16000, 4096),
  auxProvider: auxProvider(16000, 4096),
  historySpec: historySpecFor(16000),
  recordBody: true,
  steps: [
    usage(13000, {
      kind: "error",
      status: 400,
      body: '{"error":{"message":"bad request"}}',
    }),
  ],
});

// ---------------------------------------------------------------------------
// 运行时接管：脚本化时钟 / uuid / fetch
// ---------------------------------------------------------------------------

class ScriptedDate extends REAL_DATE {
  constructor(...args) {
    if (args.length === 0) super(BASE_MS + clockOffset);
    else super(...args);
  }

  static now() {
    return BASE_MS + clockOffset;
  }
}

globalThis.Date = ScriptedDate;
let uuidCounter = 0;
crypto.randomUUID = () => {
  const value = `${String(uuidCounter).padStart(8, "0")}-0000-4000-8000-000000000000`;
  uuidCounter += 1;
  return value;
};
syncBuiltinESMExports();

/** 当前用例的请求脚本队列：每步 push 期望的响应，请求到达时顺序消费。 */
let scriptQueue = [];
/** 已发生的请求：[{ kind, url, body }]。 */
let requestLog = [];

function abortError() {
  const error = new Error("This operation was aborted");
  error.name = "AbortError";
  return error;
}

/** 等待 abort（不主动 resolve）：Node 里 `runtime.abort()` 会触发 signal。 */
function neverUntilAbort(init) {
  return new Promise((resolve, reject) => {
    const signal = init?.signal;
    if (!signal) return;
    signal.addEventListener("abort", () => reject(abortError()), { once: true });
  });
}

const AUX_BASE = "http://aux.local/v1";
const MAIN_BASE = "http://main.local/v1";

globalThis.fetch = async (url, init) => {
  const target = String(url);
  const recipe = scriptQueue.shift();
  if (!recipe) throw new Error(`意外的请求（脚本队列为空）：${target}`);
  const body = init?.body ? String(init.body) : "";
  requestLog.push({ kind: recipe.kind, url: target, body });
  if (recipe.kind === "abortable") return neverUntilAbort(init);
  if (recipe.kind === "main") {
    const frames = mainFrames(recipe.text ?? "r1");
    frames[frames.length - 1].usage = {
      prompt_tokens: recipe.input,
      completion_tokens: 1,
      total_tokens: recipe.input + 1,
    };
    return new Response(sse(frames), {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  }
  if (recipe.kind === "summary") {
    return new Response(sse(summaryFrames(recipe.text ?? "WARM")), {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  }
  if (recipe.kind === "empty") {
    return new Response(sse(summaryFrames("")), {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  }
  if (recipe.kind === "status") {
    return new Response(recipe.body ?? "", {
      status: recipe.status,
      headers: { "content-type": "application/json" },
    });
  }
  throw new Error(`未知脚本响应：${recipe.kind}`);
};

// ---------------------------------------------------------------------------
// 单用例驱动
// ---------------------------------------------------------------------------

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(predicate, timeoutMs = 5000, label = "") {
  const deadline = REAL_DATE.now() + timeoutMs;
  while (REAL_DATE.now() < deadline) {
    if (predicate()) return true;
    await sleep(5);
  }
  if (!predicate()) throw new Error(`等待超时：${label}`);
  return true;
}

function noteCount(runtime) {
  return noteTexts(runtime).length;
}

function noteTexts(runtime) {
  return (runtime.current?.entries ?? [])
    .filter((entry) => entry.type === "context_note")
    .map((entry) => entry.content);
}

function recipesFor(step) {
  if (step.op === "usage") {
    const recipes = [
      { kind: "main", input: step.input, text: step.response ?? "r1" },
    ];
    const warmup = step.warmup;
    if (warmup && warmup.kind === "summary") recipes.push({ kind: "summary", text: warmup.text });
    else if (warmup && warmup.kind === "empty") recipes.push({ kind: "empty" });
    else if (warmup && warmup.kind === "error") {
      recipes.push({ kind: "status", status: warmup.status, body: warmup.body });
    } else if (warmup && warmup.kind === "reuse-reject") {
      recipes.push({ kind: "status", status: warmup.status, body: warmup.body });
      recipes.push({ kind: "summary", text: warmup.text });
    } else if (warmup && warmup.kind === "hang") {
      // 请求会挂起，等 `abortAfterStart` 触发 `runtime.abort()` 后 reject。
      recipes.push({ kind: "abortable" });
    }
    return recipes;
  }
  if (step.op === "compact") return [{ kind: "summary", text: step.summary }];
  return [];
}

async function runCase(testCase) {
  clockOffset = 0;
  scriptQueue = [];
  requestLog = [];
  const root = await mkdtemp(path.join(os.tmpdir(), `meow-warmup-${testCase.name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });

  const { AgentRuntime } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "runtime.js")).href
  );
  const providers = [testCase.provider];
  if (testCase.auxProvider) providers.push(testCase.auxProvider);
  const runtime = new AgentRuntime({
    providers,
    sessionsDir,
    homeDir: root,
    workspace,
    systemPrompt: "SYSTEM PROMPT",
    systemSegments: [],
    injectInstructions: false,
    memory: false,
    distill: false,
    learning: false,
    snapshots: { enabled: false },
    enableTaskTool: false,
    allowedTools: [],
    ...(testCase.auxProvider ? { auxProviderId: testCase.auxProvider.id } : {}),
  });
  await runtime.newSession(workspace, { approvalMode: "auto" });
  // 标题已存在时回合结束不再触发标题生成（那会额外走一次 aux provider，污染请求队列）。
  await runtime.current.appendTitle("Warmup contract");

  const history = expandHistory(testCase.historySpec ?? []);
  for (const message of history) await runtime.current.appendMessage(message);
  await runtime.current.flush();

  const systemMessages = runtime.systemMessages();
  const events = [];
  runtime.onEvent((event) => events.push(event));
  const steps = [];
  let sessionId = runtime.current.id;

  const settle = async () => {
    // 让挂在微任务 / 落盘链上的后台写先跑完（预热的 completed/failed 在 fetch 之后）。
    for (let index = 0; index < 3; index += 1) await sleep(2);
  };

  for (const step of testCase.steps) {
    const stepSessionId = sessionId;
    const eventStart = events.length;
    const noteStart = step.op === "usage" ? noteCount(runtime) : 0;
    const requestStart = requestLog.length;
    let taken = null;
    let nextSessionId = null;
    let compactNotes = [];
    let usedTokens = null;

    if (step.op === "usage") {
      scriptQueue.push(...recipesFor(step));
      await runtime.prompt(step.prompt ?? "do it");
      if (step.warmup && step.warmup.kind === "hang") {
        // 等摘要请求真的发出，再模拟用户中止（`runtime.abort()` 会 abort 掉预热 controller）。
        await waitFor(
          () => requestLog.length > requestStart,
          5000,
          `${testCase.name} 预热请求未发出`,
        );
        runtime.abort();
      }
      if (step.input > 0 && runtime.getContextUsage().source !== "usage") {
        throw new Error(`[${testCase.name}] 用量锚点失效`);
      }
      // rapid-refill 会在提示跑完时补一条 context note，之后的 `usedTokens` 会多出这条
      // 尾巴；闸门当时看到的就是脚本给的输入，所以只在没有旁路写入时校验相等。
      usedTokens = runtime.getContextUsage().usedTokens;
      // 是否真的发了预热请求决定有没有终态事件：发了就必须等到 completed/failed，
      // 没发（未过阈值 / 硬闸 / 槽位占用）就必须一条预热事件都没有。
      const issued = requestLog.slice(requestStart).filter((request) => request.kind !== "main");
      if (issued.length && step.warmup.kind !== "hang") {
        await waitFor(
          () =>
            events.slice(eventStart).some(
              (event) =>
                event.type === "compaction_warmup" &&
                (event.phase === "completed" || event.phase === "failed"),
            ),
          5000,
          `${testCase.name} 预热终态事件未出现（events=${JSON.stringify(
            events.slice(eventStart).filter((event) => event.type === "compaction_warmup"),
          )} requests=${JSON.stringify(requestLog.slice(requestStart).map((request) => [request.kind, request.url]))}）`,
        );
      }
      await settle();
    } else if (step.op === "compact") {
      scriptQueue.push(...recipesFor(step));
      const notesBefore = noteTexts(runtime);
      await runtime.compactSession();
      await settle();
      compactNotes = noteTexts(runtime).slice(notesBefore.length);
    } else if (step.op === "take") {
      const warmup = runtime.takeReadyWarmup(runtime.current);
      taken = warmup ? { summary: warmup.summary, prefixLength: warmup.prefixLength } : null;
    } else if (step.op === "advance") {
      clockOffset += step.ms;
    } else if (step.op === "cancel") {
      if (step.via === "abort") runtime.abort();
      else if (step.via === "set-model") await runtime.setModel("p", "m2");
      else if (step.via === "close-session") await runtime.closeSession();
      else throw new Error(`未知取消点：${step.via}`);
      await settle();
    } else if (step.op === "new-session") {
      await runtime.newSession(workspace, { approvalMode: "auto" });
      await runtime.current.appendTitle("Warmup contract");
      sessionId = runtime.current.id;
      nextSessionId = sessionId;
      for (const message of history) await runtime.current.appendMessage(message);
      await runtime.current.flush();
    } else {
      throw new Error(`未知步骤：${step.op}`);
    }

    // 未消费的响应 = 这一步没有发生预热请求（阈值 / 硬闸 / 槽位 / 冷却挡住了），
    // 属于预期；清掉，别让下一步的请求错位。
    scriptQueue = [];

    const stepEvents = events
      .slice(eventStart)
      .filter((event) => event.type === "compaction_warmup")
      .map((event) => JSON.stringify(event));
    const stepRequests = requestLog
      .slice(requestStart)
      .filter((request) => request.kind !== "main")
      .map((request) => ({
        url: request.url,
        bytes: Buffer.byteLength(request.body),
        ...(testCase.recordBody ? { body: request.body } : {}),
      }));
    steps.push({
      op: step.op,
      sessionId: stepSessionId,
      ...(nextSessionId ? { nextSessionId } : {}),
      events: stepEvents,
      requests: stepRequests,
      ...(step.op === "usage" ? { notes: noteCount(runtime) - noteStart } : {}),
      ...(step.op === "compact"
        ? { extraNotes: compactNotes.filter((text) => text !== CONTINUE_NOTE) }
        : {}),
      ...(step.op === "take" ? { taken } : {}),
    });
  }

  await runtime.closeSession().catch(() => undefined);
  await rm(root, { recursive: true, force: true });

  return {
    sessionId,
    systemMessages,
    steps,
  };
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

async function record() {
  await mkdir(nodeFixturesDir, { recursive: true });
  const serializable = [];
  for (const testCase of cases) {
    const result = await runCase(testCase);
    await writeFile(
      path.join(nodeFixturesDir, `${testCase.name}.json`),
      JSON.stringify(result, null, 2) + "\n",
    );
    serializable.push({
      name: testCase.name,
      provider: testCase.provider,
      auxProvider: testCase.auxProvider ?? null,
      historySpec: testCase.historySpec ?? [],
      recordBody: testCase.recordBody === true,
      systemMessages: result.systemMessages,
      initialSessionId: result.steps[0].sessionId,
      steps: testCase.steps,
    });
    process.stdout.write(`recorded ${testCase.name}\n`);
  }
  await writeFile(
    casesPath,
    JSON.stringify(
      { generatedBy: "scripts/rust-warmup-contract.mjs", cases: serializable },
      null,
      2,
    ) + "\n",
  );
}

async function check() {
  let mismatched = 0;
  for (const testCase of cases) {
    const target = path.join(nodeFixturesDir, `${testCase.name}.json`);
    let recorded;
    try {
      recorded = await readFile(target, "utf8");
    } catch {
      throw new Error(`缺少 ${target}，先跑 record`);
    }
    const result = await runCase(testCase);
    const actual = JSON.stringify(result, null, 2) + "\n";
    if (actual !== recorded) {
      mismatched += 1;
      process.stderr.write(`用例 ${testCase.name} 与录制不一致\n`);
    }
  }
  if (mismatched) process.exit(1);
  process.stdout.write("warmup contract ok\n");
}

const [command] = process.argv.slice(2);
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  process.stderr.write("用法：node scripts/rust-warmup-contract.mjs record|check\n");
  process.exit(2);
}
