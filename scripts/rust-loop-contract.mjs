#!/usr/bin/env node
/**
 * 回合循环护栏与预算的契约 fixtures（`meowcode-rs/fixtures/loop/`）。
 *
 *   node scripts/rust-loop-contract.mjs record   从 `dist/agent/{loop-guard,thinking-budget,
 *                                                turn-budget,output-budget}.js` 跑输入矩阵，
 *                                                把每一步的返回值以 `JSON.stringify` 文本原样落盘
 *   node scripts/rust-loop-contract.mjs check    用当前 dist 重跑并与录制逐条比对
 *
 * 为什么录「Node 自己的 JSON.stringify 文本」而不是「解析后的值」：
 * 这些函数的输出会原样进入模型上下文（提醒文案、占位、阻断原因），也会决定
 * `max_tokens` 与判重键。只存值会漏掉 `1e+21` / `-0` / `undefined→缺键` 这类**格式**差异，
 * 而 Rust 的 serde_json 与 JS 的 Number→String 在这些边界上并不一致；存文本才能连格式一起锁死。
 *
 * 为什么状态机用「场景」而不是「单次调用」：LoopGuard / TurnBudget 是计数器，
 * 行为藏在**调用序列**里（第 9 次才阻断、reset 才清窗口、Map 插入序才决定淘汰谁）。
 * 每个场景是一串 op，Node 与 Rust 用同一份 op 语义回放，逐步比对。
 *
 * `undefined` 没法进 JSON：每个返回值统一包成 `{ value }`，`undefined` 包成 `{}`——
 * 两者在 `JSON.stringify` 后分别是 `{"value":…}` 与 `{}`，Rust 侧照同一形状构造即可。
 * 场景需要真实文件（已读区间、版本失效），两边各自建临时工作区，`files` 是唯一输入。
 *
 * 两条录制约定：
 * - 位置参数里的 `undefined` 会被 JSON 写成 `null`，Rust 侧把 `null` 当 `undefined`；
 * - 不录抛错用例：这几个导出在类型正确的入参下都是全函数，Node 会抛 `TypeError` 的
 *   `resolveThinkingBudget(null)` / `resolveOutputBudget()` 属于调用方类型错误，
 *   Rust 的签名让它们根本表达不出来（偏差见 `meow-loop/src/lib.rs` 模块文档）。
 */
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "loop");
const distDir = path.join(repoRoot, "dist", "agent");

const load = (name) =>
  import(pathToFileURL(path.join(distDir, `${name}.js`)).href);

const modules = {
  "loop-guard": await load("loop-guard"),
  "thinking-budget": await load("thinking-budget"),
  "turn-budget": await load("turn-budget"),
  "output-budget": await load("output-budget"),
};

/** `undefined` 在 JSON 里不存在：包一层对象，缺键就是 undefined。 */
const encode = (value) => (value === undefined ? {} : { value });

// ---------------------------------------------------------------------------
// 构造器
// ---------------------------------------------------------------------------

/** 造一份 read_file 形态的输出：`N: content` 每行一条。 */
function readOutput(start, end) {
  const lines = [];
  for (let line = start; line <= end; line += 1) lines.push(`${line}: line ${line}`);
  return lines.join("\n");
}

/** `lines` 行的文件正文。 */
function fileText(lines) {
  return Array.from({ length: lines }, (_, index) => `line ${index + 1}`).join("\n");
}

const toolMessage = (callId, content, name = "read_file") => ({
  role: "tool",
  content,
  tool_call_id: callId,
  name,
});

const LEVELS3 = ["low", "medium", "high"];
const LEVELS4 = ["minimal", "low", "medium", "high"];

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

/** @type {Array<{name: string, kind: string, input: unknown}>} */
const cases = [];
const C = (name, kind, input) => cases.push({ name, kind, input });

const fn = (module, name, args) => ({ module, fn: name, args });

// ---- 常量 ------------------------------------------------------------------
for (const module of ["loop-guard", "thinking-budget", "turn-budget", "output-budget"]) {
  C(`constants.${module}`, "constants", { module });
}

// ---- thinking-budget: resolveThinkingBudget --------------------------------
// 档位与显式预算的优先级、maxTokens 的钳制边界都在这里。
const resolveCases = [
  ["none", {}],
  ["effort-minimal", { effort: "minimal" }],
  ["effort-low", { effort: "low" }],
  ["effort-medium", { effort: "medium" }],
  ["effort-high", { effort: "high" }],
  ["effort-xhigh", { effort: "xhigh" }],
  ["effort-max-default-window", { effort: "max" }],
  ["effort-max-tight-window", { effort: "max", maxTokens: 2048 }],
  ["effort-high-half-window", { effort: "high", maxTokens: 4096 }],
  ["effort-unknown", { effort: "ultra" }],
  ["effort-unknown-case-sensitive", { effort: "High" }],
  ["effort-empty-is-falsy", { effort: "" }],
  ["effort-ultra-tight", { effort: "low", maxTokens: 2047 }],
  ["effort-exact-min-window", { effort: "low", maxTokens: 2048 }],
  ["effort-window-floored", { effort: "low", maxTokens: 2048.9 }],
  ["effort-window-too-small", { effort: "medium", maxTokens: 1024 }],
  ["effort-window-zero-falls-back", { effort: "medium", maxTokens: 0 }],
  ["effort-window-null-falls-back", { effort: "medium", maxTokens: null }],
  ["effort-window-string-ignored", { effort: "medium", maxTokens: "8192" }],
  ["explicit-plain", { explicit: 5000 }],
  ["explicit-tight-window", { explicit: 5000, maxTokens: 2048 }],
  ["explicit-floored-up-to-min", { explicit: 100.7 }],
  ["explicit-just-below-min", { explicit: 1023.9 }],
  ["explicit-exactly-min", { explicit: 1024 }],
  ["explicit-zero-falls-back-to-effort", { effort: "high", explicit: 0 }],
  ["explicit-negative-falls-back", { effort: "high", explicit: -5 }],
  ["explicit-null-falls-back", { effort: "high", explicit: null }],
  ["explicit-string-is-not-a-number", { effort: "high", explicit: "5000" }],
  ["explicit-bool-is-not-a-number", { effort: "high", explicit: true }],
  ["explicit-wins-over-effort", { effort: "xhigh", explicit: 2000 }],
  ["explicit-cap-at-max", { explicit: 1e9, maxTokens: 200000 }],
  ["explicit-just-above-cap", { explicit: 131073 }],
  ["explicit-exactly-cap", { explicit: 131072 }],
  ["explicit-fit-into-room", { explicit: 3000, maxTokens: 4096 }],
  ["explicit-clamped-to-room", { explicit: 3000, maxTokens: 3000 }],
  ["explicit-one-lifted-to-min", { explicit: 1 }],
  ["explicit-with-huge-window", { explicit: 200000, maxTokens: 400000 }],
  ["explicit-with-null-window", { explicit: 4000, maxTokens: null }],
];
for (const [name, input] of resolveCases) {
  C(`thinking.resolve.${name}`, "fn", fn("thinking-budget", "resolveThinkingBudget", [input]));
}

// ---- thinking-budget: boostEffort -----------------------------------------
const boostCases = [
  ["one-step", ["low", LEVELS3, 1]],
  ["two-steps", ["low", LEVELS3, 2]],
  ["clamps-to-last", ["max", LEVELS3, 1]],
  ["huge-steps-clamp", ["minimal", LEVELS4, 1e308]],
  ["zero-steps", ["low", LEVELS3, 0]],
  ["negative-steps", ["low", LEVELS3, -1]],
  ["fractional-steps", ["low", LEVELS3, 1.5]],
  ["nan-like-unknown-level", ["ultra", LEVELS3, 1]],
  ["undefined-effort", [undefined, LEVELS3, 1]],
  ["empty-effort", ["", LEVELS3, 1]],
  ["empty-levels", ["low", [], 1]],
  ["undefined-levels", ["low", undefined, 1]],
  ["huge-steps-finite", ["low", LEVELS3, 1e308]],
  ["single-level", ["low", ["low"], 1]],
];
for (const [name, args] of boostCases) {
  C(`thinking.boost.${name}`, "fn", fn("thinking-budget", "boostEffort", args));
}

// ---- thinking-budget: floorEffort -----------------------------------------
const floorCases = [
  ["lifts-to-medium", ["low", LEVELS3, undefined]],
  ["keeps-higher", ["high", LEVELS3, undefined]],
  ["already-at-floor", ["medium", LEVELS3, undefined]],
  ["unknown-effort-untouched", ["ultra", LEVELS3, undefined]],
  ["floor-missing-from-levels", ["low", ["low", "high"], undefined]],
  ["no-levels", ["low", undefined, undefined]],
  ["undefined-effort", [undefined, LEVELS3, undefined]],
  ["empty-effort", ["", LEVELS3, undefined]],
  ["above-short-levels", ["max", ["low", "medium"], undefined]],
  ["custom-floor-low", ["minimal", LEVELS4, "low"]],
  ["custom-floor-high", ["low", LEVELS3, "high"]],
  ["floor-absent-from-levels", ["low", LEVELS3, "xhigh"]],
];
for (const [name, args] of floorCases) {
  C(`thinking.floor.${name}`, "fn", fn("thinking-budget", "floorEffort", args));
}

// ---- thinking-budget: complexityBoostSteps --------------------------------
const complexityCases = [
  ["undefined", [undefined]],
  ["empty-object", [{}]],
  ["gates-at-threshold", [{ gates: 4 }]],
  ["gates-below", [{ gates: 3.9 }]],
  ["subagents-at-threshold", [{ subagents: 2 }]],
  ["tier-t2", [{ tier: "T2" }]],
  ["tier-t1", [{ tier: "T1" }]],
  ["failures-at-threshold", [{ recentFailures: 2 }]],
  ["all-four-capped", [{ gates: 4, subagents: 2, tier: "T2", recentFailures: 2 }]],
  ["way-over-thresholds", [{ gates: 10, subagents: 5, tier: "T2", recentFailures: 9 }]],
  ["numeric-strings-coerce", [{ gates: "4" }]],
  ["nulls-count-as-zero", [{ gates: null, subagents: null }]],
  ["fractional-thresholds", [{ gates: 4.5, subagents: 2.5 }]],
  ["non-object-input", [5]],
];
for (const [name, args] of complexityCases) {
  C(`thinking.complexity.${name}`, "fn", fn("thinking-budget", "complexityBoostSteps", args));
}

// ---- thinking-budget: resolveThinkingPolicy -------------------------------
const policyCases = [
  ["empty", [{}]],
  ["effort-only", [{ effort: "low" }]],
  ["tight-window-drops-budget", [{ effort: "low", maxTokens: 1024 }]],
  ["max-effort", [{ effort: "max" }]],
  ["boost-one-step", [{ effort: "low", boost: true, reasoningLevels: LEVELS3 }]],
  ["boost-keeps-high", [{ effort: "high", boost: true, reasoningLevels: LEVELS3 }]],
  ["boost-without-medium-level", [{ effort: "low", boost: true, reasoningLevels: ["low", "high"] }]],
  ["explicit-suppresses-boost", [{ effort: "low", boost: true, explicit: 5000, reasoningLevels: LEVELS3 }]],
  ["explicit-null-still-suppresses", [{ effort: "low", boost: true, explicit: null, reasoningLevels: LEVELS3 }]],
  ["explicit-invalid-falls-back", [{ effort: "low", boost: true, explicit: 0, reasoningLevels: LEVELS3 }]],
  ["complexity-one-step", [
    { effort: "low", boost: true, reasoningLevels: LEVELS3, complexity: { gates: 4 } },
  ]],
  ["complexity-two-steps", [
    { effort: "low", boost: true, reasoningLevels: LEVELS3, complexity: { gates: 4, subagents: 2 } },
  ]],
  ["complexity-capped-then-floor", [
    {
      effort: "low",
      boost: true,
      reasoningLevels: LEVELS4,
      complexity: { gates: 4, subagents: 2, tier: "T2", recentFailures: 2 },
    },
  ]],
  ["boost-without-effort", [{ boost: true, reasoningLevels: LEVELS3 }]],
  ["boost-with-budget-window", [
    { effort: "low", boost: true, reasoningLevels: LEVELS3, maxTokens: 2048 },
  ]],
  ["unknown-effort-kept", [{ effort: "ultra" }]],
  ["tight-window-with-boost", [
    { effort: "medium", boost: true, reasoningLevels: LEVELS3, maxTokens: 2048 },
  ]],
];
for (const [name, args] of policyCases) {
  C(`thinking.policy.${name}`, "fn", fn("thinking-budget", "resolveThinkingPolicy", args));
}

// ---- turn-budget: 稳定签名与文案 ------------------------------------------
const signatureCases = [
  ["key-order", ["grep", '{"pattern":"x","path":"src"}']],
  ["reordered-keys", ["grep", '{"path":"src","pattern":"x"}']],
  ["empty-args", ["list_dir", ""]],
  ["blank-args", ["list_dir", "   "]],
  ["invalid-json", ["bash", "  {not json  "]],
  ["nested-and-unicode", [
    "read_many",
    '{"files":[{"path":"a.ts","limit":20},null,true,1.5,"中文"],"name":"木 流"}',
  ]],
  ["null-json", ["x", "null"]],
  ["number-json", ["x", "1.5"]],
  ["exponent-number", ["x", '{"path":"a.ts","offset":1e21}']],
  ["string-json", ["x", '"str"']],
  ["array-json", ["x", "[1,2,3]"]],
  ["key-order-nested", ["x", '{"b":2,"a":1,"c":{"z":true,"y":null}}']],
  ["emoji-vs-bmp-key-order", ["x", '{"😀":1,"￿":2}']],
  ["control-characters", ["x", '{"ctrl":"a\\u0001","t":"a\\tb"}']],
  ["tool-with-colon", ["mcp__x__y", '{"a":1}']],
  ["empty-tool", ["", "{}"]],
];
for (const [name, args] of signatureCases) {
  C(`turn.signature.${name}`, "fn", fn("turn-budget", "callSignature", args));
}

const reminderCases = [
  ["count-1", ["grep", 1]],
  ["count-3", ["grep", 3]],
  ["count-4", ["read_file", 4]],
  ["count-7", ["read_file", 7]],
  ["count-12", ["mcp__x__y", 12]],
  ["fractional-count", ["grep", 3.5]],
];
for (const [name, args] of reminderCases) {
  C(`turn.reminder.${name}`, "fn", fn("turn-budget", "alternatingReminder", args));
}

// ---- turn-budget: 状态机场景 ----------------------------------------------
const budgetScene = (name, config, steps) => C(name, "budgetScene", { config, steps });

budgetScene("turn.scene.unlimited", {}, [
  { op: "beginRound" },
  { op: "recordUsage", usage: { inputTokens: 900000, outputTokens: 50000 } },
  { op: "beginRound" },
  { op: "used" },
]);

budgetScene("turn.scene.limit-reached", { maxTokens: 1000 }, [
  { op: "recordUsage", usage: { inputTokens: 900, outputTokens: 200 } },
  { op: "beginRound" },
  { op: "used" },
]);

budgetScene("turn.scene.limit-exact-boundary", { maxTokens: 1000 }, [
  { op: "recordUsage", usage: { inputTokens: 500, outputTokens: 500 } },
  { op: "beginRound" },
]);

budgetScene("turn.scene.limit-one-token-short", { maxTokens: 1000 }, [
  { op: "recordUsage", usage: { inputTokens: 500, outputTokens: 499 } },
  { op: "beginRound" },
]);

budgetScene("turn.scene.max-tokens-zero-is-unlimited", { maxTokens: 0 }, [
  { op: "recordUsage", usage: { inputTokens: 10_000_000, outputTokens: 0 } },
  { op: "beginRound" },
]);

budgetScene("turn.scene.max-tokens-null-is-unlimited", { maxTokens: null }, [
  { op: "recordUsage", usage: { inputTokens: 10_000_000, outputTokens: 0 } },
  { op: "beginRound" },
]);

budgetScene("turn.scene.max-tokens-fractional-is-floored", { maxTokens: 1000.9 }, [
  { op: "recordUsage", usage: { inputTokens: 1000, outputTokens: 0 } },
  { op: "beginRound" },
  { op: "used" },
]);

budgetScene("turn.scene.cache-weight", {}, [
  { op: "recordUsage", usage: { inputTokens: 10_000, outputTokens: 0, cacheReadTokens: 9_000 } },
  { op: "used" },
]);

budgetScene("turn.scene.cache-over-total-clamped", {}, [
  { op: "recordUsage", usage: { inputTokens: 1_000, outputTokens: 0, cacheReadTokens: 5_000 } },
  { op: "used" },
]);

budgetScene("turn.scene.cache-negative", {}, [
  { op: "recordUsage", usage: { inputTokens: 1_000, outputTokens: 0, cacheReadTokens: -50 } },
  { op: "used" },
]);

budgetScene("turn.scene.output-negative-clamped", {}, [
  { op: "recordUsage", usage: { inputTokens: 0, outputTokens: -50 } },
  { op: "used" },
]);

budgetScene("turn.scene.usage-missing-fields", {}, [
  { op: "recordUsage", usage: {} },
  { op: "recordUsage" },
  { op: "recordUsage", usage: null },
  { op: "used" },
]);

budgetScene("turn.scene.usage-fractional", {}, [
  { op: "recordUsage", usage: { inputTokens: 100.5, outputTokens: 0.25 } },
  { op: "used" },
]);

budgetScene("turn.scene.usage-numeric-strings", {}, [
  { op: "recordUsage", usage: { inputTokens: "1000", outputTokens: "5" } },
  { op: "used" },
]);

budgetScene("turn.scene.cache-only-no-input", {}, [
  { op: "recordUsage", usage: { cacheReadTokens: 500 } },
  { op: "used" },
]);

budgetScene("turn.scene.rebase-down", {}, [
  { op: "recordUsage", usage: { inputTokens: 10_000, outputTokens: 0 } },
  { op: "rebase", usedTokens: 2_000 },
  { op: "used" },
]);

budgetScene("turn.scene.rebase-up-ignored", {}, [
  { op: "recordUsage", usage: { inputTokens: 1_000, outputTokens: 0 } },
  { op: "rebase", usedTokens: 9_000 },
  { op: "used" },
]);

budgetScene("turn.scene.rebase-negative-ignored", {}, [
  { op: "recordUsage", usage: { inputTokens: 1_000, outputTokens: 0 } },
  { op: "rebase", usedTokens: -5 },
  { op: "used" },
]);

budgetScene("turn.scene.rebase-null-is-zero", {}, [
  { op: "recordUsage", usage: { inputTokens: 1_000, outputTokens: 0 } },
  { op: "rebase", usedTokens: null },
  { op: "used" },
]);

budgetScene("turn.scene.rebase-fractional-floored", {}, [
  { op: "recordUsage", usage: { inputTokens: 1_000, outputTokens: 0 } },
  { op: "rebase", usedTokens: 999.9 },
  { op: "used" },
]);

budgetScene("turn.scene.observe-adjacent-duplicate", {}, [
  { op: "observe", signature: "grep:{}", mutating: false },
  { op: "observe", signature: "grep:{}", mutating: false },
  { op: "observe", signature: "grep:{}", mutating: false },
  { op: "observe", signature: "grep:{}", mutating: false },
]);

budgetScene("turn.scene.observe-alternating", {}, [
  { op: "observeRaw", tool: "grep", raw: '{"a":1}' },
  { op: "observeRaw", tool: "read_file", raw: '{"b":2}' },
  { op: "observeRaw", tool: "grep", raw: '{"a":1}' },
  { op: "observeRaw", tool: "read_file", raw: '{"b":2}' },
  { op: "observeRaw", tool: "grep", raw: '{"a":1}' },
  { op: "observeRaw", tool: "read_file", raw: '{"b":2}' },
]);

budgetScene("turn.scene.observe-mutating-clears", {}, [
  { op: "observeRaw", tool: "grep", raw: '{"a":1}' },
  { op: "observeRaw", tool: "read_file", raw: '{"b":2}' },
  { op: "observeRaw", tool: "grep", raw: '{"a":1}' },
  { op: "observeRaw", tool: "edit_file", raw: '{"c":3}', mutating: true },
  { op: "observeRaw", tool: "grep", raw: '{"a":1}' },
  { op: "observeRaw", tool: "read_file", raw: '{"b":2}' },
]);

budgetScene("turn.scene.observe-window-cap", {}, [
  // 13 个互不相同的只读签名：窗口只留最近 12 个，最早的那个被挤掉后重新出现只算 1 次。
  ...Array.from({ length: 13 }, (_, index) => ({ op: "observe", signature: `tool${index}:{}` })),
  { op: "observe", signature: "tool0:{}" },
  { op: "observe", signature: "tool1:{}" },
  { op: "observe", signature: "tool1:{}" },
]);

budgetScene("turn.scene.observe-no-colon", {}, [
  { op: "observe", signature: "plain", mutating: false },
  { op: "observe", signature: "other", mutating: false },
  { op: "observe", signature: "plain", mutating: false },
  { op: "observe", signature: "other", mutating: false },
  { op: "observe", signature: "plain", mutating: false },
]);

budgetScene("turn.scene.observe-colon-in-tool", {}, [
  { op: "observe", signature: "mcp__x__y:{\"a\":1}", mutating: false },
  { op: "observe", signature: "mcp__x__z:{\"a\":1}", mutating: false },
  { op: "observe", signature: "mcp__x__y:{\"a\":1}", mutating: false },
  { op: "observe", signature: "mcp__x__z:{\"a\":1}", mutating: false },
  { op: "observe", signature: "mcp__x__y:{\"a\":1}", mutating: false },
]);

budgetScene("turn.scene.observe-empty-signature", {}, [
  { op: "observe", signature: "", mutating: false },
  { op: "observe", signature: "x", mutating: false },
  { op: "observe", signature: "", mutating: false },
  { op: "observe", signature: "x", mutating: false },
  { op: "observe", signature: "", mutating: false },
]);

budgetScene("turn.scene.limit-after-rebase", { maxTokens: 1000 }, [
  { op: "recordUsage", usage: { inputTokens: 5_000, outputTokens: 0 } },
  { op: "beginRound" },
  { op: "rebase", usedTokens: 10 },
  { op: "beginRound" },
  { op: "used" },
]);

// ---- loop-guard: 纯函数与类 -----------------------------------------------
C("loop.block-message.read_file", "fn", fn("loop-guard", "loopBlockMessage", ["read_file"]));
C("loop.block-message.unicode", "fn", fn("loop-guard", "loopBlockMessage", ["读 文件"]));
C("loop.block-message.empty", "fn", fn("loop-guard", "loopBlockMessage", [""]));

// ---- loop-guard: 连续重复 / 提醒 / 硬阻断 ---------------------------------
const guardScene = (name, steps, files) =>
  C(`loop.${name}`, "guardScene", { files: files ?? {}, steps });

/** 同一输入重复 n 次的步骤序列。 */
const repeatedNotes = (n, options = {}) =>
  Array.from({ length: n }, () => ({
    op: "note",
    session: options.session ?? "s1",
    tool: options.tool ?? "grep",
    input: options.input ?? { path: "a.ts" },
    output: options.output ?? "same output",
  }));

guardScene("repeat.reminder-ladder", [
  ...repeatedNotes(10),
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.block-before-threshold", [
  ...repeatedNotes(7),
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.block-no-notes", [
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.key-order-does-not-reset", [
  { op: "note", session: "s1", tool: "grep", input: { a: 1, b: 2 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { b: 2, a: 1 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { a: 1, b: 2 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { b: 2, a: 1 }, output: "o" },
]);

guardScene("repeat.arg-micro-change-breaks-the-chain", [
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts " }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts " }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "o" },
]);

guardScene("repeat.different-tool-resets", [
  ...repeatedNotes(2),
  { op: "note", session: "s1", tool: "glob", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s1", tool: "glob", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s1", tool: "glob", input: { path: "a.ts" }, output: "o" },
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.different-output-resets", [
  ...repeatedNotes(8),
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "changed" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "changed" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "changed" },
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.empty-output-counts", [...repeatedNotes(3, { output: "" })]);

guardScene("repeat.null-input", [
  { op: "note", session: "s1", tool: "grep", input: null, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: null, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: null, output: "o" },
]);

guardScene("repeat.unicode-output-fingerprint", [
  { op: "note", session: "s1", tool: "grep", input: { q: "中文" }, output: "结果 😀" },
  { op: "note", session: "s1", tool: "grep", input: { q: "中文" }, output: "结果 😀" },
  { op: "note", session: "s1", tool: "grep", input: { q: "中文" }, output: "结果 😀" },
  { op: "note", session: "s1", tool: "grep", input: { q: "中文" }, output: "结果 😀😀" },
]);

guardScene("repeat.number-format-equality", [
  { op: "note", session: "s1", tool: "grep", input: { n: 1 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { n: 1.0 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { n: 1e0 }, output: "o" },
]);

guardScene("repeat.big-number-equality", [
  { op: "note", session: "s1", tool: "grep", input: { n: 1e21 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { n: 1000000000000000000000 }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { n: 1e21 }, output: "o" },
]);

guardScene("repeat.nested-key-order", [
  { op: "note", session: "s1", tool: "grep", input: { a: { b: 1, c: 2 } }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { a: { c: 2, b: 1 } }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { a: { b: 1, c: 2 } }, output: "o" },
]);

guardScene("repeat.array-input", [
  { op: "note", session: "s1", tool: "read_many", input: { files: ["a", "b"] }, output: "o" },
  { op: "note", session: "s1", tool: "read_many", input: { files: ["a", "b"] }, output: "o" },
  { op: "note", session: "s1", tool: "read_many", input: { files: ["a", "b"] }, output: "o" },
  { op: "block", session: "s1", tool: "read_many", input: { files: ["a", "b"] } },
]);

guardScene("repeat.sessions-isolated", [
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s2", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s2", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "note", session: "s2", tool: "grep", input: { path: "a.ts" }, output: "o" },
  { op: "block", session: "s2", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.reset-clears-and-advances-turn", [
  ...repeatedNotes(8),
  { op: "reset", session: "s1" },
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
  { op: "note", session: "s1", tool: "grep", input: { path: "a.ts" }, output: "same output" },
]);

guardScene("repeat.reset-other-session-keeps-state", [
  ...repeatedNotes(8),
  { op: "reset", session: "s2" },
  { op: "block", session: "s1", tool: "grep", input: { path: "a.ts" } },
]);

guardScene("repeat.block-tool-unicode", [
  ...repeatedNotes(8, { tool: "读 文件" }),
  { op: "block", session: "s1", tool: "读 文件", input: { path: "a.ts" } },
]);

guardScene("repeat.block-args-prefix-tool", [
  ...repeatedNotes(8, { tool: "grep" }),
  { op: "block", session: "s1", tool: "grep ", input: { path: "a.ts" } },
]);

// ---- loop-guard: 跨回合同结果去重 -----------------------------------------
const SOURCE_LIST = "src/a.ts\nsrc/b.ts";
const dedupeSteps = (tool, input, output, extra = []) => [
  { op: "reset", session: "s" },
  { op: "dedupe", tool, input, output, callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: tool, content: output },
  { op: "dedupe", tool, input, output, callId: "c2" },
  ...extra,
];

guardScene("dedupe.hit", [...dedupeSteps("glob", { pattern: "*.ts" }, SOURCE_LIST)]);
guardScene("dedupe.hit-twice-same-turn", [
  ...dedupeSteps("glob", { pattern: "*.ts" }, SOURCE_LIST, [
    { op: "dedupe", tool: "glob", input: { pattern: "*.ts" }, output: SOURCE_LIST, callId: "c3" },
  ]),
]);
guardScene("dedupe.utf16-length", [
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "😀😀", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "😀😀" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "😀😀", callId: "c2" },
]);

// 四个允许去重的工具逐一验证：store 之后换一个回合必须命中。
for (const tool of ["list_dir", "glob", "grep", "read_many"]) {
  guardScene(`dedupe.tool-${tool}`, [...dedupeSteps(tool, { a: 1 }, "same")]);
}
// 其余工具（命令、写类、子 Agent、动态 MCP）一律不进索引：第二回合必须给 null。
for (const tool of ["run_command", "run_code", "write_file", "edit_file", "task", "mcp__x__y", "read_file"]) {
  guardScene(`dedupe.tool-${tool}-excluded`, [
    { op: "reset", session: "s" },
    { op: "dedupe", tool, input: { a: 1 }, output: "same", callId: "c1" },
    { op: "reset", session: "s" },
    { op: "message", callId: "c1", name: tool, content: "same" },
    { op: "dedupe", tool, input: { a: 1 }, output: "same", callId: "c2" },
  ]);
}

guardScene("dedupe.expiry-boundary", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  ...Array.from({ length: 6 }, () => ({ op: "reset", session: "s" })),
  { op: "message", callId: "c1", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.expiry-past-window", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  ...Array.from({ length: 7 }, () => ({ op: "reset", session: "s" })),
  { op: "message", callId: "c1", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.no-refresh-on-hit", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  ...Array.from({ length: 6 }, () => ({ op: "reset", session: "s" })),
  { op: "message", callId: "c1", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c3" },
]);

guardScene("dedupe.needs-visible-result", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "[summarized] 3 matches" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.needs-visible-elided", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "[grep output elided: 900 chars]" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.needs-visible-empty-content", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.needs-visible-tool-role", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "say", content: "same" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.changed-output", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "first", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "first" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "second", callId: "c2" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "first" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "second", callId: "c3" },
]);

guardScene("dedupe.changed-args", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { q: "y" }, output: "same", callId: "c2" },
]);

guardScene("dedupe.reordered-args-hit", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { b: 2, a: 1 }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { a: 1, b: 2 }, output: "same", callId: "c2" },
]);

guardScene("dedupe.lru-eviction", [
  // 128 条索引进满，第 129 条把最旧的一条挤掉；被挤掉的键必须给 null，隔壁的仍然命中。
  ...Array.from({ length: 129 }, (_, index) => ({
    op: "dedupe",
    tool: "grep",
    input: { i: index },
    output: "same",
    callId: `c${index}`,
  })),
  { op: "message", callId: "c0", name: "grep", content: "same" },
  { op: "message", callId: "c127", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { i: 0 }, output: "same", callId: "x0" },
  { op: "dedupe", tool: "grep", input: { i: 127 }, output: "same", callId: "x127" },
]);

guardScene("dedupe.clear-read-versions", [
  { op: "reset", session: "s" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c1" },
  { op: "reset", session: "s" },
  { op: "message", callId: "c1", name: "grep", content: "same" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c2" },
  { op: "clearReadVersions" },
  { op: "dedupe", tool: "grep", input: { q: "x" }, output: "same", callId: "c3" },
]);

// ---- loop-guard: 已读区间（真实文件） --------------------------------------
guardScene("coverage.stub.full-cover", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "stub", callId: "c2", input: { path: "a.ts", limit: 200 } },
  { op: "stub", callId: "c3", input: { path: "a.ts", offset: 100, limit: 50 } },
  { op: "stub", callId: "c4", input: { path: "a.ts" } },
  { op: "stub", callId: "c5", input: { path: "a.ts", offset: 150, limit: 100 } },
  { op: "stub", callId: "c6", input: { path: "a.ts", offset: 500, limit: 400 } },
  { op: "coverageCount" },
], { "a.ts": fileText(600) });

guardScene("coverage.stub.request-converges-at-eof", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 500, end: 600, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(500, 600) },
  // offset 550 + limit 400 会越过文件末尾，请求区间收敛到 600 —— 覆盖到了就该命中。
  { op: "stub", callId: "c2", input: { path: "a.ts", offset: 550, limit: 400 } },
  { op: "stub", callId: "c3", input: { path: "a.ts", offset: 499, limit: 2 } },
], { "a.ts": fileText(600) });

guardScene("coverage.stub.not-read-file", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "stub", callId: "c2", callName: "grep", input: { path: "a.ts", limit: 200 } },
], { "a.ts": fileText(600) });

for (const [name, content] of [
  ["elided", "[read_file output elided: 4000 chars]"],
  ["summarized", "[summarized] read 200 lines"],
  ["blank", ""],
]) {
  guardScene(`coverage.stub.invisible-${name}`, [
    { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
    { op: "message", callId: "c1", content },
    { op: "stub", callId: "c2", input: { path: "a.ts", limit: 200 } },
  ], { "a.ts": fileText(600) });
}

guardScene("coverage.stub.missing-contributor", [
  // 两段之间留空档（不相邻就不会合并），这样「谁贡献了这段」才可分辨。
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 100, total: 600 } },
  { op: "remember", callId: "c2", input: { path: "a.ts" }, range: { start: 300, end: 400, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 100) },
  // c2 的结果不在上下文里：300-400 这段不能命中；c1 的仍然可以。
  { op: "stub", callId: "c3", input: { path: "a.ts", offset: 300, limit: 100 } },
  { op: "stub", callId: "c4", input: { path: "a.ts", limit: 100 } },
  { op: "export" },
], { "a.ts": fileText(600) });

guardScene("coverage.stub.after-file-change", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "stub", callId: "c2", input: { path: "a.ts", limit: 200 } },
  { op: "write", path: "a.ts", content: "totally different content\n" },
  { op: "stub", callId: "c3", input: { path: "a.ts", limit: 200 } },
], { "a.ts": fileText(600) });

guardScene("coverage.ranges.reset-on-new-version", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 300, end: 400, total: 600 } },
  { op: "write", path: "a.ts", content: `${fileText(600)}\nextra line\n` },
  { op: "remember", callId: "c2", input: { path: "a.ts" }, range: { start: 1, end: 100, total: 601 } },
  { op: "message", callId: "c2", content: readOutput(1, 100) },
  { op: "stub", callId: "c3", input: { path: "a.ts", limit: 100 } },
  { op: "stub", callId: "c4", input: { path: "a.ts", offset: 300, limit: 100 } },
  { op: "export" },
], { "a.ts": fileText(600) });

guardScene("coverage.ranges.merge-adjacent", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 100, total: 2000 } },
  { op: "remember", callId: "c2", input: { path: "a.ts" }, range: { start: 101, end: 200, total: 2000 } },
  { op: "message", callId: "c1", content: readOutput(1, 100) },
  { op: "message", callId: "c2", content: readOutput(101, 200) },
  { op: "stub", callId: "c3", input: { path: "a.ts", limit: 200 } },
  { op: "export" },
], { "a.ts": fileText(2000) });

guardScene("coverage.ranges.overlap-keeps-both-call-ids", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 150, total: 600 } },
  { op: "remember", callId: "c2", input: { path: "a.ts" }, range: { start: 100, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 150) },
  // 合并后的区间由 c1 + c2 共同贡献：只看得到 c1 时不能命中（后半段其实已经被摘要掉）。
  { op: "stub", callId: "c3", input: { path: "a.ts", offset: 120, limit: 50 } },
  { op: "message", callId: "c2", content: readOutput(100, 200) },
  { op: "stub", callId: "c4", input: { path: "a.ts", offset: 120, limit: 50 } },
  { op: "export" },
], { "a.ts": fileText(600) });

guardScene("coverage.ranges.cap-evicts-oldest", [
  ...Array.from({ length: 10 }, (_, index) => ({
    op: "remember",
    callId: `c${index}`,
    input: { path: "a.ts" },
    range: { start: 1 + index * 20, end: 10 + index * 20, total: 2000 },
  })),
  { op: "message", callId: "c0", content: readOutput(1, 10) },
  { op: "message", callId: "c9", content: readOutput(181, 190) },
  // 最早两段被挤掉：c0 的区间不再命中；c9 的仍然命中。
  { op: "stub", callId: "s0", input: { path: "a.ts", offset: 1, limit: 10 } },
  { op: "stub", callId: "s9", input: { path: "a.ts", offset: 181, limit: 10 } },
  { op: "export" },
], { "a.ts": fileText(2000) });

guardScene("coverage.remember.ignores-reversed-range", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 200, end: 100, total: 600 } },
  { op: "coverageCount" },
  { op: "stub", callId: "c2", input: { path: "a.ts" } },
], { "a.ts": fileText(600) });

guardScene("coverage.remember.ignores-empty-path", [
  { op: "remember", callId: "c1", input: { path: "   " }, range: { start: 1, end: 10, total: 600 } },
  { op: "remember", callId: "c2", input: {}, range: { start: 1, end: 10, total: 600 } },
  { op: "coverageCount" },
], { "a.ts": fileText(600) });

guardScene("coverage.remember.ignores-missing-file", [
  { op: "remember", callId: "c1", input: { path: "nope.ts" }, range: { start: 1, end: 10, total: 600 } },
  { op: "coverageCount" },
], { "a.ts": fileText(600) });

guardScene("coverage.remember.trims-path", [
  { op: "remember", callId: "c1", input: { path: "  a.ts  " }, range: { start: 1, end: 100, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 100) },
  { op: "stub", callId: "c2", input: { path: "a.ts", limit: 100 } },
  { op: "stub", callId: "c3", input: { path: "  a.ts ", limit: 100 } },
], { "a.ts": fileText(600) });

guardScene("coverage.remember.total-floored", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 5, total: 0 } },
  { op: "message", callId: "c1", content: readOutput(1, 5) },
  { op: "fully", target: "a.ts" },
  { op: "export" },
], { "a.ts": fileText(20) });

guardScene("coverage.remember-at-direct-path", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 20, total: 20 } },
  { op: "message", callId: "c1", content: readOutput(1, 20) },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.window.offset-and-limit-coercion", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 50, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 50) },
  // offset: 0 / "abc" / null 都被 || 拉回 1；limit: 0 拉回 400。
  { op: "stub", callId: "c2", input: { path: "a.ts", offset: 0, limit: 50 } },
  { op: "stub", callId: "c3", input: { path: "a.ts", offset: "abc", limit: 50 } },
  { op: "stub", callId: "c4", input: { path: "a.ts", offset: null, limit: 50 } },
  { op: "stub", callId: "c5", input: { path: "a.ts", offset: "1", limit: "50" } },
  { op: "stub", callId: "c6", input: { path: "a.ts", offset: 1, limit: 0 } },
], { "a.ts": fileText(600) });

guardScene("coverage.trim.covered-head", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "trim", input: { path: "a.ts", limit: 400 }, output: readOutput(1, 400) },
], { "a.ts": fileText(600) });

guardScene("coverage.trim.below-half", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 50, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 50) },
  { op: "trim", input: { path: "a.ts", limit: 400 }, output: readOutput(1, 400) },
  { op: "trim", input: { path: "a.ts", limit: 101 }, output: readOutput(1, 101) },
  { op: "trim", input: { path: "a.ts", limit: 100 }, output: readOutput(1, 100) },
], { "a.ts": fileText(600) });

guardScene("coverage.trim.no-line-shape", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "trim", input: { path: "a.ts", limit: 400 }, output: "plain\nlines\nhere" },
], { "a.ts": fileText(600) });

guardScene("coverage.trim.mid-file-request", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "trim", input: { path: "a.ts", offset: 100, limit: 100 }, output: readOutput(100, 199) },
  { op: "trim", input: { path: "a.ts", offset: 50, limit: 40 }, output: readOutput(50, 89) },
], { "a.ts": fileText(600) });

guardScene("coverage.trim.request-past-eof", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 20, total: 20 } },
  { op: "message", callId: "c1", content: readOutput(1, 20) },
  { op: "trim", input: { path: "a.ts", limit: 1000 }, output: readOutput(1, 20) },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.complete", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 20, total: 20 } },
  { op: "message", callId: "c1", content: readOutput(1, 20) },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.stopped-short", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 10, total: 20 } },
  { op: "message", callId: "c1", content: readOutput(1, 10) },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.after-file-change", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 20, total: 20 } },
  { op: "message", callId: "c1", content: readOutput(1, 20) },
  { op: "write", path: "a.ts", content: "changed\n" },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.invisible-contributor", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 20, total: 20 } },
  { op: "message", callId: "c1", content: "[read_file output elided: 900 chars]" },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.adjacent-ranges", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 10, total: 20 } },
  { op: "rememberAt", callId: "c2", target: "a.ts", range: { start: 11, end: 20, total: 20 } },
  { op: "message", callId: "c1", content: readOutput(1, 10) },
  { op: "message", callId: "c2", content: readOutput(11, 20) },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.no-messages", [
  { op: "rememberAt", callId: "c1", target: "a.ts", range: { start: 1, end: 20, total: 20 } },
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.fully.unknown-file", [
  { op: "fully", target: "a.ts" },
], { "a.ts": fileText(20) });

guardScene("coverage.lru.file-limit", [
  // 65 个文件只留 64 个：最早的那个被淘汰，最新的仍然命中。
  ...Array.from({ length: 65 }, (_, index) => ({
    op: "remember",
    callId: `c${index}`,
    input: { path: `f${index}.ts` },
    range: { start: 1, end: 5, total: 5 },
  })),
  { op: "message", callId: "c0", content: readOutput(1, 5) },
  { op: "message", callId: "c64", content: readOutput(1, 5) },
  { op: "coverageCount" },
  { op: "stub", callId: "old", input: { path: "f0.ts", limit: 5 } },
  { op: "stub", callId: "new", input: { path: "f64.ts", limit: 5 } },
], Object.fromEntries(
  Array.from({ length: 65 }, (_, index) => [`f${index}.ts`, fileText(5)]),
));

guardScene("coverage.restore.roundtrip", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "restoreExported", from: "main", guard: "other" },
  // 恢复出来的区间没有贡献 callId → 可见性校验自动通过，占位直接命中。
  { op: "stub", guard: "other", callId: "c2", input: { path: "a.ts", limit: 200 } },
  { op: "fully", guard: "other", target: "b.ts" },
  { op: "export", guard: "other" },
], { "a.ts": fileText(600) });

guardScene("coverage.restore.version-mismatch", [
  { op: "restore", snapshot: [
    { file: "does-not-exist.ts", version: "1:2:3", total: 600, ranges: [{ start: 1, end: 200 }] },
  ] },
  { op: "coverageCount" },
  { op: "stub", callId: "c1", input: { path: "does-not-exist.ts" } },
]);

guardScene("coverage.restore.skips-incomplete-entries", [
  { op: "restore", snapshot: [
    { file: "", version: "1:2:3", total: 10, ranges: [{ start: 1, end: 2 }] },
    { file: "a.ts", version: "", total: 10, ranges: [{ start: 1, end: 2 }] },
    { file: "a.ts", version: "1:2:3", total: 10, ranges: [] },
  ] },
  { op: "coverageCount" },
]);

guardScene("coverage.clear-read-versions-drops-windows", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 200, total: 600 } },
  { op: "message", callId: "c1", content: readOutput(1, 200) },
  { op: "stub", callId: "c2", input: { path: "a.ts", limit: 200 } },
  { op: "clearReadVersions" },
  { op: "stub", callId: "c3", input: { path: "a.ts", limit: 200 } },
  { op: "coverageCount" },
], { "a.ts": fileText(600) });

guardScene("coverage.allow-outside-workspace", [
  { op: "remember", callId: "c1", input: { path: "a.ts" }, range: { start: 1, end: 100, total: 600 }, allowOutside: true },
  { op: "message", callId: "c1", content: readOutput(1, 100) },
  { op: "stub", callId: "c2", input: { path: "a.ts", limit: 100 }, allowOutside: true },
], { "a.ts": fileText(600) });

// ---- output-budget: 与 meow-context 的重叠面 -------------------------------
// 这些用例直接打 `meow_context::budget::resolve_output_budget`：Node 侧是
// `resolveOutputBudget`，两边必须同值同键序。
const outputCases = [
  ["unknown-window", { configuredMaxTokens: 8192, inputTokens: 1000 }],
  ["unknown-window-default", { inputTokens: 0 }],
  ["window-clamps", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 15000 }],
  ["window-available-exact-min", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 18720 }],
  ["window-overflow", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 19500 }],
  ["window-overflow-boundary", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 18721 }],
  ["available-above-configured", { configuredMaxTokens: 4096, contextWindow: 200000, inputTokens: 1000 }],
  ["measured-anchor", {
    configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 1000, measuredInputTokens: 15000,
  }],
  ["measured-zero-falls-back", {
    configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 1000, measuredInputTokens: 0,
  }],
  ["measured-negative-falls-back", {
    configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 1000, measuredInputTokens: -5,
  }],
  ["measured-string-ignored", {
    configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 1000, measuredInputTokens: "15000",
  }],
  ["measured-fractional-floored", {
    configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 1000, measuredInputTokens: 15000.9,
  }],
  ["measured-overflow-source", {
    configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 1000, measuredInputTokens: 19500,
  }],
  ["configured-below-min", { configuredMaxTokens: 100, contextWindow: 200000, inputTokens: 0 }],
  ["configured-zero", { configuredMaxTokens: 0, contextWindow: 200000, inputTokens: 0 }],
  ["configured-negative", { configuredMaxTokens: -100, contextWindow: 200000, inputTokens: 0 }],
  ["configured-null", { configuredMaxTokens: null, contextWindow: 200000, inputTokens: 0 }],
  ["configured-string-coerces", { configuredMaxTokens: "8192", contextWindow: 20000, inputTokens: 15000 }],
  ["configured-fractional-floored", { configuredMaxTokens: 4096.9, contextWindow: 200000, inputTokens: 0 }],
  ["window-zero", { configuredMaxTokens: 8192, contextWindow: 0, inputTokens: 1000 }],
  ["window-negative", { configuredMaxTokens: 8192, contextWindow: -5, inputTokens: 1000 }],
  ["window-null", { configuredMaxTokens: 8192, contextWindow: null, inputTokens: 1000 }],
  ["window-string-coerces", { configuredMaxTokens: 8192, contextWindow: "20000", inputTokens: 15000 }],
  ["input-zero", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 0 }],
  ["input-negative", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: -1000 }],
  ["input-fractional-floored", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: 15000.9 }],
  ["input-string-coerces", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: "15000" }],
  ["input-null", { configuredMaxTokens: 8192, contextWindow: 20000, inputTokens: null }],
  ["huge-window", { configuredMaxTokens: 32768, contextWindow: 2_000_000, inputTokens: 100 }],
  ["tiny-window", { configuredMaxTokens: 8192, contextWindow: 1000, inputTokens: 0 }],
  ["no-fields-at-all", {}],
];
for (const [name, input] of outputCases) {
  C(`output.resolve.${name}`, "fn", fn("output-budget", "resolveOutputBudget", [input]));
}

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------

function constants(module) {
  const ns = modules[module];
  const names = Object.keys(ns)
    .filter((name) => typeof ns[name] !== "function")
    .sort();
  const out = {};
  for (const name of names) out[name] = ns[name];
  return out;
}

function callFn(module, name, args) {
  const target = modules[module][name];
  if (typeof target !== "function") {
    throw new Error(`no such export ${module}.${name}`);
  }
  return target(...args);
}

async function runGuardScene(state) {
  const dir = await mkdtemp(path.join(tmpdir(), "meowcode-loop-"));
  try {
    for (const [name, content] of Object.entries(state.files ?? {})) {
      const target = path.join(dir, name);
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, content, "utf8");
    }
    const guards = new Map();
    const messageLog = new Map();
    const guardOf = (id = "main") => {
      if (!guards.has(id)) guards.set(id, new modules["loop-guard"].LoopGuard());
      return guards.get(id);
    };
    const messagesOf = (id = "main") => {
      if (!messageLog.has(id)) messageLog.set(id, []);
      return messageLog.get(id);
    };
    const out = [];
    for (const step of state.steps ?? []) {
      const allow = step.allowOutside ?? false;
      const guard = guardOf(step.guard);
      const messages = messagesOf(step.guard);
      switch (step.op) {
        case "note":
          out.push(encode(guard.noteResult(step.session, step.tool, step.input, step.output)));
          break;
        case "block":
          out.push(encode(guard.blockNotice(step.session, step.tool, step.input)));
          break;
        case "reset":
          guard.reset(step.session);
          out.push(encode());
          break;
        case "dedupe":
          out.push(encode(
            guard.dedupeRepeatedResult(step.tool, step.input, step.output, step.callId, messages),
          ));
          break;
        case "message":
          messages.push(toolMessage(step.callId, step.content, step.name ?? "read_file"));
          out.push(encode());
          break;
        case "say":
          messages.push({ role: "user", content: step.content ?? "" });
          out.push(encode());
          break;
        case "remember":
          await guard.rememberReadRange(dir, step.callId, step.input, step.range, allow);
          out.push(encode());
          break;
        case "rememberAt":
          await guard.rememberReadRangeAt(dir, step.callId, step.target, step.range, allow);
          out.push(encode());
          break;
        case "stub": {
          const call = {
            id: step.callId ?? "c",
            type: "function",
            function: { name: step.callName ?? "read_file", arguments: "{}" },
          };
          out.push(encode(
            await guard.repeatedReadStub(dir, messages, call, step.input, allow),
          ));
          break;
        }
        case "trim":
          out.push(encode(
            await guard.trimCoveredReadPrefix(dir, messages, step.input, step.output, allow),
          ));
          break;
        case "fully":
          out.push(encode(await guard.fullyCovered(dir, messages, step.target, allow)));
          break;
        case "write":
          await writeFile(path.join(dir, step.path), step.content, "utf8");
          out.push(encode());
          break;
        case "export":
          out.push(encode(guard.exportCoverage().map((entry) => ({
            file: path.basename(entry.file),
            total: entry.total,
            ranges: entry.ranges,
          }))));
          break;
        case "restoreExported":
          // 导出源与恢复目标是两个实例：验证快照能跨实例重建区间。
          await guardOf(step.guard ?? "other").restoreCoverage(
            guardOf(step.from ?? "main").exportCoverage(),
          );
          out.push(encode());
          break;
        case "restore":
          await guard.restoreCoverage(step.snapshot);
          out.push(encode());
          break;
        case "clearReadVersions":
          guard.clearReadVersions();
          out.push(encode());
          break;
        case "coverageCount":
          out.push(encode(guard.exportCoverage().length));
          break;
        default:
          throw new Error(`unknown guard op ${step.op}`);
      }
    }
    return out;
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

function runBudgetScene(state) {
  const budget = new modules["turn-budget"].TurnBudget(state.config ?? {});
  const out = [];
  for (const step of state.steps ?? []) {
    switch (step.op) {
      case "beginRound":
        out.push(encode(budget.beginRound()));
        break;
      case "recordUsage":
        budget.recordUsage(step.usage);
        out.push(encode());
        break;
      case "used":
        out.push(encode(budget.usedTokens));
        break;
      case "rebase":
        budget.rebase(step.usedTokens);
        out.push(encode());
        break;
      case "observe":
        out.push(encode(budget.observeCall(step.signature, step.mutating ?? false)));
        break;
      case "observeRaw":
        out.push(encode(budget.observeCall(
          modules["turn-budget"].callSignature(step.tool, step.raw),
          step.mutating ?? false,
        )));
        break;
      default:
        throw new Error(`unknown budget op ${step.op}`);
    }
  }
  return out;
}

async function runCase(entry) {
  switch (entry.kind) {
    case "constants":
      return encode(constants(entry.input.module));
    case "fn":
      return encode(callFn(entry.input.module, entry.input.fn, entry.input.args));
    case "guardScene":
      return await runGuardScene(entry.input);
    case "budgetScene":
      return runBudgetScene(entry.input);
    default:
      throw new Error(`unknown case kind ${entry.kind}`);
  }
}

async function record() {
  const results = [];
  for (const entry of cases) {
    const value = await runCase(entry);
    results.push({ name: entry.name, json: JSON.stringify(value) });
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(
      { generatedBy: "scripts/rust-loop-contract.mjs", count: cases.length, cases },
      null,
      2,
    )}\n`,
    "utf8",
  );
  await writeFile(
    path.join(fixturesDir, "expected.json"),
    `${JSON.stringify(
      {
        generatedBy: "scripts/rust-loop-contract.mjs",
        node: process.version,
        platform: process.platform,
        count: results.length,
        results,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${results.length} loop contract cases to ` +
      path.relative(repoRoot, fixturesDir).split(path.sep).join("/"),
  );
}

async function check() {
  const expectedPath = path.join(fixturesDir, "expected.json");
  let expected;
  try {
    expected = JSON.parse(await readFile(expectedPath, "utf8"));
  } catch {
    throw new Error(`${expectedPath} is missing: run \`node scripts/rust-loop-contract.mjs record\``);
  }
  const byName = new Map(expected.results.map((entry) => [entry.name, entry.json]));
  const drifted = [];
  for (const entry of cases) {
    const recorded = byName.get(entry.name);
    if (recorded === undefined) {
      drifted.push(`${entry.name}: not recorded`);
      continue;
    }
    const actual = JSON.stringify(await runCase(entry));
    if (recorded !== actual) {
      drifted.push(`${entry.name}:\n  recorded ${recorded}\n  actual   ${actual}`);
    }
  }
  for (const name of byName.keys()) {
    if (!cases.some((entry) => entry.name === name)) drifted.push(`${name}: case removed`);
  }
  if (drifted.length) {
    throw new Error(`loop contract drifted from dist (${drifted.length}):\n${drifted.join("\n")}`);
  }
  console.log(`loop contract matches the recording (${cases.length} cases)`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-loop-contract.mjs <record|check>");
  process.exitCode = 1;
}