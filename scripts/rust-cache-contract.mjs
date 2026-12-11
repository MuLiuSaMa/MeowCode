#!/usr/bin/env node
/**
 * 前缀缓存诊断的契约 fixtures（`meowcode-rs/fixtures/cache/`）。
 *
 *   node scripts/rust-cache-contract.mjs record   从 `dist/agent/cache-diagnostics.js` 导入
 *                                                 `classifyCache` / `resolveMinCacheableTokens`，
 *                                                 跑输入矩阵，把每条入参与 `JSON.stringify`
 *                                                 输出原样写进 `cases.json`；再跑一遍多轮
 *                                                 请求矩阵写进 `prefix-cases.json`
 *   node scripts/rust-cache-contract.mjs check    用当前 dist 重跑并与两份 fixtures 逐字节比对
 *
 * 为什么存「JSON.stringify 的原文」而不是解析后的值：契约要连**字段有无**（`reason`
 * 缺省不出现）、**键序**（`state` → `reason`）与 reason 文案一起锁死；Rust 侧回放的是
 * 入参文本，两边任一漂移（改分支顺序、把 `undefined` 记成 `0`、换协议兜底）都会炸。
 *
 * 矩阵覆盖：3 个协议 × 有无 `cacheReadTokens` × `prefixChanged` 变/不变（脚本与 Rust
 * 测试都断言这 12 格齐全），再加上写量、输入长度跨最小可缓存粒度、idleMs 跨 5m/1h
 * TTL 边界、`changedSegments` 的各种形状。`resolveMinCacheableTokens` 另按分档表覆盖。
 *
 * `prefix-cases.json` 锁的是**没有对外导出**的那层状态（`runtime.ts` 的
 * `noteRequestStart` / `rebaseRequestMeta` / usage 归因）：连续多轮、各段变化/不变、
 * 工具目录增删改写、system 分段变化、会话切换与基线 LRU。每条用例是一串步骤，输出是
 * 逐步骤的 `JSON.stringify` 数组，Rust 用同一份步骤回放 `meow-cache` 的状态机。
 *
 * 录制前提：先 `pnpm build:agent`（`dist/agent/cache-diagnostics.js` 是 tsc 产物）。
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "cache");
const casesPath = path.join(fixturesDir, "cases.json");
const modulePath = path.join(repoRoot, "dist", "agent", "cache-diagnostics.js");

const PROTOCOLS = [
  "anthropic-messages",
  "openai-chat-completions",
  "openai-responses",
];
const SHORT = {
  "anthropic-messages": "anthropic",
  "openai-chat-completions": "openai-chat",
  "openai-responses": "openai-responses",
};

// ---------------------------------------------------------------------------
// 构造器
// ---------------------------------------------------------------------------

/** 按 TS 声明顺序拼观测对象；`undefined` 的键直接不出现（= 未报告）。 */
function observation({
  protocol = "openai-chat-completions",
  cacheTtl,
  cacheReadTokens,
  cacheWriteTokens,
  inputTokens,
  prefixChanged = false,
  changedSegments,
  hadSamePrefixBefore = true,
  idleMs = 1_000,
}) {
  const out = { protocol };
  if (cacheTtl !== undefined) out.cacheTtl = cacheTtl;
  if (cacheReadTokens !== undefined) out.cacheReadTokens = cacheReadTokens;
  if (cacheWriteTokens !== undefined) out.cacheWriteTokens = cacheWriteTokens;
  if (inputTokens !== undefined) out.inputTokens = inputTokens;
  out.prefixChanged = prefixChanged;
  if (changedSegments !== undefined) out.changedSegments = changedSegments;
  out.hadSamePrefixBefore = hadSamePrefixBefore;
  out.idleMs = idleMs;
  return out;
}

const numLabel = (value) => {
  if (value === undefined) return "absent";
  if (value === null) return "null";
  return String(value).replace(".", "_");
};

const segmentLabel = (segments) => {
  if (segments === undefined) return "absent";
  if (segments.length === 0) return "empty";
  return segments.map((segment) => segment.replace(/[^A-Za-z0-9]/g, "_")).join("+");
};

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

/** @type {Array<{name: string, fn: string, args: string[], note?: string}>} */
const cases = [];
const names = new Set();

function push(entry) {
  if (names.has(entry.name)) throw new Error(`duplicate case name ${entry.name}`);
  names.add(entry.name);
  cases.push(entry);
}

/** 入参是 `[input]` 或 `[input, options]`；`args` 逐条存 `JSON.stringify` 原文。 */
const classifyCase = (name, input, options) => {
  const args = options === undefined ? [input] : [input, options];
  push({ name, fn: "classifyCache", args: args.map((arg) => JSON.stringify(arg)) });
};

const resolveCase = (name, protocol, model) => {
  push({
    name,
    fn: "resolveMinCacheableTokens",
    args: [protocol, model].map((arg) => JSON.stringify(arg)),
  });
};

// ---- 1. 命中优先：warm 不因前缀变化而降级 -----------------------------------
for (const protocol of PROTOCOLS) {
  for (const read of [1, 8_000]) {
    for (const prefixChanged of [false, true]) {
      for (const [segLabel, changedSegments] of [
        ["no-segments", undefined],
        ["segments", ["tools", "system[1]"]],
      ]) {
        classifyCase(
          `classifyCache.warm.${SHORT[protocol]}.read-${read}.${
            prefixChanged ? "prefix-changed" : "stable"
          }.${segLabel}`,
          observation({ protocol, cacheReadTokens: read, prefixChanged, changedSegments, inputTokens: 10_000 }),
        );
      }
    }
  }
}

// ---- 2. changedSegments 的形状（含空数组 / 空串 / 中文 / 分隔符本身） --------
const SEGMENTS = [
  ["absent", undefined],
  ["empty", []],
  ["blank", [""]],
  ["tools", ["tools"]],
  ["system-1", ["system[1]"]],
  ["tools+system-1", ["tools", "system[1]"]],
  ["chinese", ["工具", "system[2]"]],
  ["plus", ["a+b", "c"]],
];
for (const [label, changedSegments] of SEGMENTS) {
  classifyCase(
    `classifyCache.segments.cold.${label}`,
    observation({
      protocol: "anthropic-messages",
      inputTokens: 10_000,
      cacheReadTokens: 0,
      prefixChanged: true,
      changedSegments,
    }),
  );
  classifyCase(
    `classifyCache.segments.warm.${label}`,
    observation({
      protocol: "anthropic-messages",
      inputTokens: 10_000,
      cacheReadTokens: 8_000,
      prefixChanged: true,
      changedSegments,
    }),
  );
  // 前缀没变时 changedSegments 不参与 reason，哪怕它是非空数组
  classifyCase(
    `classifyCache.segments.cold-prefix-unchanged.${label}`,
    observation({
      protocol: "anthropic-messages",
      inputTokens: 10_000,
      cacheReadTokens: 0,
      prefixChanged: false,
      changedSegments,
    }),
  );
}

// ---- 3. 未报告：undefined / null 都必须先于所有「0 命中」归因 ----------------
for (const protocol of PROTOCOLS) {
  classifyCase(
    `classifyCache.not-reported.${SHORT[protocol]}.plain`,
    observation({ protocol, inputTokens: 10_000 }),
  );
  // 其它条件全部就位（超 TTL、换了前缀、低于粒度、有写量），仍然只能报 not_reported
  classifyCase(
    `classifyCache.not-reported.${SHORT[protocol]}.all-conditions`,
    observation({
      protocol,
      cacheTtl: "5m",
      cacheWriteTokens: 5_000,
      inputTokens: 100,
      prefixChanged: true,
      changedSegments: ["tools"],
      hadSamePrefixBefore: false,
      idleMs: 3_600_001,
    }),
  );
  classifyCase(
    `classifyCache.not-reported.${SHORT[protocol]}.null-read`,
    observation({ protocol, cacheReadTokens: null, inputTokens: 10_000 }),
  );
}

// ---- 4. 0 命中主网格：协议 × 前缀 × 首次 × 输入长度 -------------------------
for (const protocol of PROTOCOLS) {
  for (const prefixChanged of [false, true]) {
    for (const hadSamePrefixBefore of [false, true]) {
      for (const inputTokens of [500, 2_048, 10_000]) {
        classifyCase(
          `classifyCache.miss.${SHORT[protocol]}.prefix-${
            prefixChanged ? "changed" : "stable"
          }.${hadSamePrefixBefore ? "seen" : "first"}.tokens-${numLabel(inputTokens)}`,
          observation({
            protocol,
            cacheReadTokens: 0,
            prefixChanged,
            hadSamePrefixBefore,
            inputTokens,
          }),
        );
      }
    }
  }
}

// ---- 5. 最小可缓存粒度：inputTokens 跨档 × options 显式值 -------------------
const INPUT_TOKENS = [undefined, 0, -5, 0.5, 500, 1_023.9, 1_024, 2_047.999, 2_048, 2_048.5, 10_000];
const MIN_OPTIONS = [undefined, 0, 1_024, 2_048, 4_096];
for (const inputTokens of INPUT_TOKENS) {
  for (const minCacheableTokens of MIN_OPTIONS) {
    classifyCase(
      `classifyCache.granularity.tokens-${numLabel(inputTokens)}.min-${numLabel(minCacheableTokens)}`,
      observation({ cacheReadTokens: 0, inputTokens }),
      minCacheableTokens === undefined ? undefined : { minCacheableTokens },
    );
  }
}
// `??` 语义：对象里给 null / 缺键都回落 2048；显式 0 是有效阈值
classifyCase(
  "classifyCache.granularity.options-null",
  observation({ protocol: "anthropic-messages", cacheReadTokens: 0, inputTokens: 500 }),
  { minCacheableTokens: null },
);
classifyCase(
  "classifyCache.granularity.options-empty",
  observation({ protocol: "anthropic-messages", cacheReadTokens: 0, inputTokens: 500 }),
  {},
);
classifyCase(
  "classifyCache.granularity.options-zero",
  observation({ protocol: "anthropic-messages", cacheReadTokens: 0, inputTokens: 500 }),
  { minCacheableTokens: 0 },
);
// 粒度判定先于写量：3k 输入在 4096 档下即使写了缓存也只能报 below_cache_granularity
classifyCase(
  "classifyCache.granularity.before-write",
  observation({ cacheReadTokens: 0, cacheWriteTokens: 2_000, inputTokens: 3_000 }),
  { minCacheableTokens: 4_096 },
);

// ---- 6. TTL：idleMs 跨 5m / 1h 边界（严格大于才算过期） ---------------------
const IDLE_MS = [0, 299_999, 300_000, 300_001, 3_600_000, 3_600_001];
for (const protocol of PROTOCOLS) {
  for (const cacheTtl of [undefined, "5m", "1h"]) {
    for (const idleMs of IDLE_MS) {
      classifyCase(
        `classifyCache.ttl.${SHORT[protocol]}.${cacheTtl ?? "none"}.idle-${numLabel(idleMs)}`,
        observation({ protocol, cacheReadTokens: 0, cacheTtl, idleMs, inputTokens: 10_000 }),
      );
    }
  }
}

// ---- 7. 判定顺序：粒度 / 首次 / 前缀都先于 TTL ------------------------------
for (const protocol of PROTOCOLS) {
  classifyCase(
    `classifyCache.precedence.granularity-over-ttl.${SHORT[protocol]}`,
    observation({
      protocol,
      cacheReadTokens: 0,
      cacheTtl: "5m",
      idleMs: 3_600_001,
      inputTokens: 500,
    }),
  );
  classifyCase(
    `classifyCache.precedence.first-request-over-ttl.${SHORT[protocol]}`,
    observation({
      protocol,
      cacheReadTokens: 0,
      cacheTtl: "5m",
      idleMs: 3_600_001,
      hadSamePrefixBefore: false,
      inputTokens: 10_000,
    }),
  );
  classifyCase(
    `classifyCache.precedence.prefix-over-ttl.${SHORT[protocol]}`,
    observation({
      protocol,
      cacheReadTokens: 0,
      cacheTtl: "5m",
      idleMs: 3_600_001,
      prefixChanged: true,
      inputTokens: 10_000,
    }),
  );
}

// ---- 8. 写量：只有 > 0 才算「写了没读回」 -----------------------------------
for (const protocol of PROTOCOLS) {
  for (const cacheWriteTokens of [undefined, 0, 1, 5_000, -7]) {
    classifyCase(
      `classifyCache.write.${SHORT[protocol]}.write-${numLabel(cacheWriteTokens)}`,
      observation({ protocol, cacheReadTokens: 0, cacheWriteTokens, inputTokens: 10_000 }),
    );
  }
}

// TTL 先于写量：过期时即使写了缓存也报 idle_exceeded_ttl
for (const protocol of PROTOCOLS) {
  for (const [cacheTtl, idleMs] of [
    ["5m", 300_001],
    ["1h", 3_600_001],
  ]) {
    for (const cacheWriteTokens of [undefined, 5_000]) {
      classifyCase(
        `classifyCache.precedence.ttl-over-write.${SHORT[protocol]}.${cacheTtl}.write-${numLabel(
          cacheWriteTokens,
        )}`,
        observation({ protocol, cacheReadTokens: 0, cacheTtl, idleMs, cacheWriteTokens, inputTokens: 10_000 }),
      );
    }
  }
}

// ---- 9. 协议差异：同一份观测只换 protocol -----------------------------------
for (const protocol of PROTOCOLS) {
  classifyCase(
    `classifyCache.protocol.write-no-readback.${SHORT[protocol]}`,
    observation({ protocol, cacheReadTokens: 0, cacheWriteTokens: 5_000, inputTokens: 10_000 }),
  );
  classifyCase(
    `classifyCache.protocol.negative-read.${SHORT[protocol]}`,
    observation({ protocol, cacheReadTokens: -1, inputTokens: 10_000 }),
  );
}
// 恰好等于 TTL（不过期）+ 有写量 → 写读不回，而不是空闲逐出
for (const protocol of PROTOCOLS) {
  for (const [cacheTtl, idleMs] of [
    ["5m", 300_000],
    ["1h", 3_600_000],
  ]) {
    classifyCase(
      `classifyCache.ttl.exact-boundary-with-write.${SHORT[protocol]}.${cacheTtl}`,
      observation({
        protocol,
        cacheReadTokens: 0,
        cacheTtl,
        idleMs,
        cacheWriteTokens: 5_000,
        inputTokens: 10_000,
      }),
    );
  }
}
classifyCase(
  "classifyCache.warm.fractional-read",
  observation({ cacheReadTokens: 0.000_001, inputTokens: 10_000 }),
);

// ---- 10. `??` / 真值判断里的 null：与缺键同义，但不能是「明确的 0」 ----------
for (const protocol of PROTOCOLS) {
  classifyCase(
    `classifyCache.nullish.write-null.${SHORT[protocol]}`,
    observation({ protocol, cacheReadTokens: 0, cacheWriteTokens: null, inputTokens: 10_000 }),
  );
  classifyCase(
    `classifyCache.nullish.ttl-null.${SHORT[protocol]}`,
    observation({ protocol, cacheReadTokens: 0, cacheTtl: null, idleMs: 3_600_001, inputTokens: 10_000 }),
  );
}
classifyCase(
  "classifyCache.nullish.input-tokens-null",
  observation({ cacheReadTokens: 0, inputTokens: null }),
);
classifyCase(
  "classifyCache.nullish.segments-null",
  observation({
    protocol: "anthropic-messages",
    cacheReadTokens: 0,
    prefixChanged: true,
    changedSegments: null,
    inputTokens: 10_000,
  }),
);

// ---- 11. resolveMinCacheableTokens：协议 + 模型分档 --------------------------
const ANTHROPIC_MODELS = [
  "claude-sonnet-4-5",
  "claude-opus-4-1",
  "claude-haiku-4",
  "claude-4",
  "CLAUDE-SONNET-4-5",
  "claude-3-5-haiku",
  "claude-3-7-sonnet",
  "claude-3-5-sonnet-20241022",
  "claude-3-7",
  "claude-3-opus",
  "claude-3-sonnet-20240229",
  "claude-3-haiku",
  "claude-3-haiku-20240307",
  "my-gateway-model",
  "",
  "claude-2",
  "claude-instant-4",
  "xclaude-3-opus",
  "claude-3-opus-4",
  "claude-sonnet-4.5",
  "claude-3-5",
  "claude-3-7-haiku",
  "claude-3-opuss",
  "claude-3-sonnetx",
  "claude-4o",
  "claude-opus-4",
  "claude-haiku-45",
  "Claude-3-Opus",
  "claude-3-5-sonnet",
  "claude-3-7-opus",
  "claude-3.5-sonnet",
];
for (const model of ANTHROPIC_MODELS) {
  const suffix = model === "" ? "empty" : model.replace(/[^A-Za-z0-9.-]/g, "_");
  resolveCase(`resolveMinCacheableTokens.anthropic.${suffix}`, "anthropic-messages", model);
}
for (const protocol of ["openai-chat-completions", "openai-responses"]) {
  for (const model of ["deepseek-chat", "gpt-5.6", "claude-sonnet-4-5"]) {
    resolveCase(
      `resolveMinCacheableTokens.${SHORT[protocol]}.${model.replace(/[^A-Za-z0-9.-]/g, "_")}`,
      protocol,
      model,
    );
  }
}

// ---------------------------------------------------------------------------
// 跑用例 / 校验
// ---------------------------------------------------------------------------

async function loadModule() {
  const module = await import(pathToFileURL(modulePath).href);
  for (const name of [
    "CACHE_MIN_INPUT_TOKENS",
    "TTL_MS",
    "classifyCache",
    "resolveMinCacheableTokens",
  ]) {
    if (!(name in module)) {
      throw new Error(`${modulePath} 缺少导出 ${name}：先运行 \`pnpm build:agent\``);
    }
  }
  return module;
}

/** 每条实参从自己的 `JSON.stringify` 文本恢复后调用 dist —— 与 Rust 回放同一份字节。 */
function evaluate(module, testCase) {
  const fn = module[testCase.fn];
  if (typeof fn !== "function") throw new Error(`unknown export ${testCase.fn}`);
  return fn(...testCase.args.map((arg) => JSON.parse(arg)));
}

/** 矩阵缩水或漏格都在这里炸，录制与 check 共用。 */
function assertMatrix(entries) {
  const classify = entries.filter((entry) => entry.fn === "classifyCache");
  if (classify.length < 200) {
    throw new Error(`classifyCache 用例只有 ${classify.length} 条，至少 200 条`);
  }
  const combos = new Set();
  for (const entry of classify) {
    const input = JSON.parse(entry.args[0]);
    const hasRead = typeof input.cacheReadTokens === "number";
    combos.add(`${input.protocol}|${hasRead ? "read" : "no-read"}|${input.prefixChanged ? "changed" : "same"}`);
  }
  const missing = [];
  for (const protocol of PROTOCOLS) {
    for (const read of ["read", "no-read"]) {
      for (const changed of ["changed", "same"]) {
        if (!combos.has(`${protocol}|${read}|${changed}`)) missing.push(`${protocol} × ${read} × ${changed}`);
      }
    }
  }
  if (missing.length) throw new Error(`矩阵缺格：${missing.join("、")}`);
}

// ---------------------------------------------------------------------------
// 前缀诊断状态机（多轮请求）的录放
//
// 纯函数（diffPrefix / classifyCache / 指纹）已经在 `cases.json` 与 context 契约里
// 逐字节钉死过；这一半锁的是 `runtime.ts` 里**没有对外导出**的那层状态：
// `noteRequestStart` 的采集与基线写入、`rebaseRequestMeta` 的改写、`recordUsage`
// 里 cacheState / cacheReason 的优先级。脚本只把那段簿记照抄一遍，**所有判定**
// 仍然发生在 import 进来的 dist 代码里（diffPrefix / prefixChangeSegments /
// classifyCache / fingerprintTools，以及专门用来取同一份 16 位 sha1 的
// PromptTrajectoryRecorder —— 与 runtime 的 `hash` 是同一个表达式）。
// ---------------------------------------------------------------------------

const prefixCasesPath = path.join(fixturesDir, "prefix-cases.json");
const prefixModulePaths = {
  cache: modulePath,
  catalog: path.join(repoRoot, "dist", "agent", "tool-catalog.js"),
  trajectory: path.join(repoRoot, "dist", "agent", "prompt-trajectory.js"),
};
const MIN_PREFIX_CASES = 120;

/** 工具定义的最小形状；键序就是 `JSON.stringify(tool.function)` 的顺序。 */
function tool(name, description, parameters, extra = {}) {
  return { type: "function", function: { name, description, parameters, ...extra } };
}

const READ_SCHEMA = {
  type: "object",
  properties: { path: { type: "string" } },
  required: ["path"],
};
const WRITE_SCHEMA = {
  type: "object",
  properties: { path: { type: "string" }, content: { type: "string" } },
  required: ["path", "content"],
};
const WRITE_SCHEMA_V2 = {
  type: "object",
  properties: { path: { type: "string" }, content: { type: "string" }, encoding: { type: "string" } },
  required: ["path", "content"],
};

const SYSTEM_BASELINE = "# baseline\n你是 MeowCode。";
const SYSTEM_RULES = "## rules\n- 先读再改";

const SESSION_A = "session-a";
const SESSION_B = "session-b";
const PROVIDER_A = "provider-a";
const PROVIDER_B = "provider-b";
const T0 = 1_700_000_000_000;
const MODEL_BY_PROTOCOL = {
  "anthropic-messages": "claude-sonnet-4-5",
  "openai-chat-completions": "deepseek-chat",
  "openai-responses": "gpt-5.6",
};

const sys = (content) => ({ role: "system", content });
const user = (content) => ({ role: "user", content });

function toolsBase() {
  return [
    tool("read_file", "读文件", { ...READ_SCHEMA, properties: { ...READ_SCHEMA.properties } }),
    tool("write_file", "写文件", { ...WRITE_SCHEMA, properties: { ...WRITE_SCHEMA.properties } }),
  ];
}

/** 计划元信息（键序对齐 `runtime.ts` 的快照字面量）。 */
function metaPlan(overrides = {}) {
  return [
    ["profile", overrides.profile ?? "anthropic-native"],
    ["ttl", overrides.ttl ?? "5m"],
    ["breakpoints", overrides.breakpoints ?? "tools,system1,anchor,tail"],
    ["sessionKey", overrides.sessionKey ?? "session-a:main"],
  ];
}

function begin(overrides = {}) {
  return {
    kind: "begin",
    sessionId: SESSION_A,
    providerId: PROVIDER_A,
    nowMs: T0,
    messages: [sys(SYSTEM_BASELINE), sys(SYSTEM_RULES), user("第一问")],
    tools: toolsBase(),
    meta: metaPlan(),
    ...overrides,
  };
}

function rebase(overrides = {}) {
  return {
    kind: "rebase",
    sessionId: SESSION_A,
    providerId: PROVIDER_A,
    nowMs: T0 + 1_000,
    messages: [sys(SYSTEM_BASELINE), sys(SYSTEM_RULES), user("第一问")],
    tools: toolsBase(),
    ...overrides,
  };
}

function usage(overrides = {}) {
  return {
    kind: "usage",
    sessionId: SESSION_A,
    providerId: PROVIDER_A,
    protocol: "openai-chat-completions",
    model: "deepseek-chat",
    inputTokens: 20_000,
    cacheReadTokens: 0,
    ...overrides,
  };
}

const switchSession = () => ({ kind: "switchSession" });
const reasonOverride = (reason) => ({ kind: "setReasonOverride", reason });

/** 第二轮相对第一轮动了什么（矩阵的「各段变化」维度）。 */
function changeKind(kind) {
  const tools = toolsBase();
  switch (kind) {
    case "none":
      return {};
    case "user-only":
      return { messages: [sys(SYSTEM_BASELINE), sys(SYSTEM_RULES), user("第二问")] };
    case "tools-add":
      return { tools: [...tools, tool("grep", "搜索文件内容", READ_SCHEMA)] };
    case "tools-remove":
      return { tools: tools.slice(0, 1) };
    case "tools-rewrite":
      return { tools: [tool("read_file", "读文件（新版）", READ_SCHEMA), tools[1]] };
    case "tools-params":
      return { tools: [tools[0], tool("write_file", "写文件", WRITE_SCHEMA_V2)] };
    // 只加 `function.strict`：整体工具指纹的口径是 name + {description, parameters}，
    // 于是 diff.tools 为 false 而 toolChanges 非空 —— 段名与 changed 的不一致要锁住。
    case "tools-strict":
      return { tools: [tool("read_file", "读文件", READ_SCHEMA, { strict: true }), tools[1]] };
    case "system-0":
      return {
        messages: [sys(`${SYSTEM_BASELINE}\n（补充）`), sys(SYSTEM_RULES), user("第二问")],
      };
    case "system-1":
      return {
        messages: [sys(SYSTEM_BASELINE), sys(`${SYSTEM_RULES}\n- 用中文`), user("第二问")],
      };
    case "system-append":
      return {
        messages: [
          sys(SYSTEM_BASELINE),
          sys(SYSTEM_RULES),
          sys("## style\n用中文回答"),
          user("第二问"),
        ],
      };
    case "system-shrink":
      return { messages: [sys(SYSTEM_BASELINE), user("第二问")] };
    case "system-swap":
      return { messages: [sys(SYSTEM_RULES), sys(SYSTEM_BASELINE), user("第二问")] };
    default:
      throw new Error(`unknown change kind ${kind}`);
  }
}

/** @type {Array<{name: string, steps: Array<Record<string, unknown>>}>} */
const prefixCases = [];
const prefixNames = new Set();

function addPrefixScenario(name, steps) {
  if (prefixNames.has(name)) throw new Error(`duplicate prefix case ${name}`);
  prefixNames.add(name);
  prefixCases.push({ name, steps });
}

/** 按轮次把 nowMs 往前推：`idleMs` 是判定 TTL 的依据。 */
function turnAt(index, step) {
  return { ...step, nowMs: T0 + index * 2_000 };
}

// ---- 1. 连续多轮：内容完全不变（冷 / 暖两种上报） ---------------------------
for (const protocol of PROTOCOLS) {
  const model = MODEL_BY_PROTOCOL[protocol];
  addPrefixScenario(`prefix.steady.cold.${SHORT[protocol]}`, [
    begin({ nowMs: T0 }),
    usage({ protocol, model }),
    begin({ nowMs: T0 + 2_000 }),
    usage({ protocol, model }),
    begin({ nowMs: T0 + 4_000 }),
    usage({ protocol, model }),
  ]);
  addPrefixScenario(`prefix.steady.warm.${SHORT[protocol]}`, [
    begin({ nowMs: T0 }),
    usage({ protocol, model, cacheReadTokens: 8_000 }),
    begin({ nowMs: T0 + 2_000 }),
    usage({ protocol, model, cacheReadTokens: 8_000 }),
  ]);
  // 服务商不报 read（undefined）与明确 0 是两回事
  addPrefixScenario(`prefix.steady.not-reported.${SHORT[protocol]}`, [
    begin({ nowMs: T0 }),
    usage({ protocol, model, cacheReadTokens: undefined }),
    begin({ nowMs: T0 + 2_000 }),
    usage({ protocol, model, cacheReadTokens: undefined }),
  ]);
}

// ---- 2. 各段变化 × 协议 × 命中 ---------------------------------------------
const CHANGE_KINDS = [
  "none",
  "user-only",
  "tools-add",
  "tools-remove",
  "tools-rewrite",
  "tools-params",
  "tools-strict",
  "system-0",
  "system-1",
  "system-append",
  "system-shrink",
  "system-swap",
];
for (const kind of CHANGE_KINDS) {
  for (const protocol of PROTOCOLS) {
    for (const hit of ["miss", "hit"]) {
      const model = MODEL_BY_PROTOCOL[protocol];
      addPrefixScenario(`prefix.change.${kind}.${SHORT[protocol]}.${hit}`, [
        begin({ nowMs: T0 }),
        usage({ protocol, model }),
        begin({ nowMs: T0 + 2_000, ...changeKind(kind) }),
        usage({ protocol, model, cacheReadTokens: hit === "hit" ? 8_000 : 0 }),
      ]);
    }
  }
}

// ---- 3. 会话切换：基线按「会话 × provider」分开存 ----------------------------
addPrefixScenario("prefix.session.switch-back", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    sessionId: SESSION_B,
    nowMs: T0 + 2_000,
    messages: [sys(`${SYSTEM_BASELINE}\n# 另一个会话`), sys(SYSTEM_RULES), user("第一问")],
  }),
  usage({ sessionId: SESSION_B }),
  switchSession(),
  begin({ nowMs: T0 + 4_000 }),
  usage({}),
]);
addPrefixScenario("prefix.session.new-session-same-prefix", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ sessionId: SESSION_B, nowMs: T0 + 2_000 }),
  usage({ sessionId: SESSION_B }),
  switchSession(),
  begin({ sessionId: SESSION_B, nowMs: T0 + 4_000 }),
  usage({ sessionId: SESSION_B }),
]);
addPrefixScenario("prefix.session.interleave-providers", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ providerId: PROVIDER_B, nowMs: T0 + 1_000 }),
  usage({ providerId: PROVIDER_B }),
  begin({ nowMs: T0 + 2_000 }),
  usage({}),
  begin({ providerId: PROVIDER_B, nowMs: T0 + 3_000 }),
  usage({ providerId: PROVIDER_B }),
]);
addPrefixScenario("prefix.session.usage-after-switch", [
  begin({ nowMs: T0 }),
  switchSession(),
  usage({}),
]);
addPrefixScenario("prefix.session.switch-clears-emitted", [
  begin({ nowMs: T0 }),
  usage({}),
  switchSession(),
  begin({ nowMs: T0 + 2_000 }),
  usage({}),
]);
addPrefixScenario("prefix.session.unknown-usage-before-begin", [
  switchSession(),
  usage({}),
]);

// ---- 4. 基线容量：17 个「会话 × provider」把第一条挤出 LRU ------------------
{
  const steps = [];
  for (let index = 0; index < 17; index += 1) {
    const sessionId = `session-${index}`;
    steps.push(
      begin({
        sessionId,
        nowMs: T0 + index * 2_000,
        meta: metaPlan({ sessionKey: `${sessionId}:main` }),
      }),
      usage({ sessionId }),
    );
  }
  // s0 已被淘汰 → hadPrevious=false；s16 是最新一条 → hadPrevious=true
  steps.push(begin({ sessionId: "session-0", nowMs: T0 + 40_000 }), usage({ sessionId: "session-0" }));
  steps.push(begin({ sessionId: "session-16", nowMs: T0 + 42_000 }), usage({ sessionId: "session-16" }));
  addPrefixScenario("prefix.baseline.lru-eviction", steps);
}

// ---- 5. hook 改写后换基线（plugin_rewrite） --------------------------------
addPrefixScenario("prefix.rebase.rewrites-baseline", [
  begin({ nowMs: T0 }),
  rebase({ tools: [tool("read_file", "读文件（插件改写）", READ_SCHEMA), toolsBase()[1]] }),
  usage({}),
  // 下一轮用改写后的工具表：基线已经是改写后的字节，所以 samePrefix 仍为 true
  begin({
    nowMs: T0 + 2_000,
    tools: [tool("read_file", "读文件（插件改写）", READ_SCHEMA), toolsBase()[1]],
  }),
  usage({}),
]);
addPrefixScenario("prefix.rebase.no-op", [
  begin({ nowMs: T0 }),
  rebase({}),
  usage({}),
]);
addPrefixScenario("prefix.rebase.without-current", [
  begin({ nowMs: T0 }),
  // 切会话后当前请求已作废：改写只换基线，不再改段名
  switchSession(),
  rebase({ tools: [tool("read_file", "读文件（插件改写）", READ_SCHEMA)] }),
  usage({}),
]);
addPrefixScenario("prefix.rebase.system-only", [
  begin({ nowMs: T0 }),
  rebase({ messages: [sys(SYSTEM_BASELINE), sys(`${SYSTEM_RULES}\n- 插件追加`), user("第一问")] }),
  usage({}),
]);
// 请求开始时前缀本来就变了：改写会把段名换成 plugin_rewrite，于是进 reason
addPrefixScenario("prefix.rebase.after-prefix-change", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ nowMs: T0 + 2_000, ...changeKind("system-0") }),
  rebase({
    nowMs: T0 + 2_500,
    messages: changeKind("system-0").messages,
    tools: [tool("read_file", "读文件（插件改写）", READ_SCHEMA), toolsBase()[1]],
  }),
  usage({}),
]);

// ---- 6. 原因覆盖（tools_added 这类只有调用方知道成因的变化） ----------------
addPrefixScenario("prefix.override.consumed-once", [
  begin({ nowMs: T0 }),
  usage({}),
  reasonOverride("tools_added"),
  begin({ nowMs: T0 + 2_000, ...changeKind("tools-add") }),
  usage({}),
  begin({ nowMs: T0 + 4_000, ...changeKind("system-0") }),
  usage({}),
]);
addPrefixScenario("prefix.override.waits-for-change", [
  begin({ nowMs: T0 }),
  usage({}),
  reasonOverride("tools_added"),
  begin({ nowMs: T0 + 2_000 }),
  usage({}),
  begin({ nowMs: T0 + 4_000, ...changeKind("system-1") }),
  usage({}),
]);
addPrefixScenario("prefix.override.with-warm-hit", [
  begin({ nowMs: T0 }),
  usage({}),
  reasonOverride("tools_added"),
  begin({ nowMs: T0 + 2_000, ...changeKind("tools-rewrite") }),
  usage({ cacheReadTokens: 8_000 }),
]);

// ---- 7. 状态去重：状态没变就不重复给 reason --------------------------------
addPrefixScenario("prefix.emitted.same-state", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ nowMs: T0 + 2_000 }),
  usage({}),
  begin({ nowMs: T0 + 4_000 }),
  usage({}),
]);
addPrefixScenario("prefix.emitted.state-cycles", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ nowMs: T0 + 2_000 }),
  usage({ cacheReadTokens: 8_000 }),
  begin({ nowMs: T0 + 4_000 }),
  usage({}),
]);
addPrefixScenario("prefix.emitted.warm-twice", [
  begin({ nowMs: T0 }),
  usage({ cacheReadTokens: 8_000 }),
  begin({ nowMs: T0 + 2_000 }),
  usage({ cacheReadTokens: 8_000 }),
]);

// ---- 8. usage 门禁：会话 / provider / inputTokens / 没有请求 ----------------
addPrefixScenario("prefix.gate.other-session", [
  begin({ nowMs: T0 }),
  usage({ sessionId: SESSION_B }),
]);
addPrefixScenario("prefix.gate.other-provider", [
  begin({ nowMs: T0 }),
  usage({ providerId: PROVIDER_B }),
]);
addPrefixScenario("prefix.gate.missing-input-tokens", [
  begin({ nowMs: T0 }),
  usage({ inputTokens: undefined }),
]);
addPrefixScenario("prefix.gate.before-any-request", [usage({})]);

// ---- 9. 计划元信息漂移：不算内容前缀变化 -----------------------------------
for (const [label, overrides] of [
  ["profile", { profile: "qwen" }],
  ["ttl", { ttl: "1h" }],
  ["breakpoints", { breakpoints: "system0,tail" }],
  ["session-key", { sessionKey: "session-a:side" }],
]) {
  addPrefixScenario(`prefix.meta.drift-${label}`, [
    begin({ nowMs: T0 }),
    usage({}),
    begin({ nowMs: T0 + 2_000, meta: metaPlan(overrides) }),
    usage({}),
  ]);
}
// 只有键序变了：metaChanged 不该出现
addPrefixScenario("prefix.meta.reordered-keys", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    nowMs: T0 + 2_000,
    meta: [...metaPlan()].reverse(),
  }),
  usage({}),
]);

// ---- 10. Unicode：UTF-16 口径（中文 / 代理对 / meta 键排序） ----------------
addPrefixScenario("prefix.unicode.cjk-system", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    nowMs: T0 + 2_000,
    messages: [sys(`${SYSTEM_BASELINE}\n中文补充`), sys(SYSTEM_RULES), user("第二问")],
  }),
  usage({}),
]);
addPrefixScenario("prefix.unicode.emoji-system", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    nowMs: T0 + 2_000,
    messages: [sys(`${SYSTEM_BASELINE} 🐱`), sys(SYSTEM_RULES), user("第二问")],
  }),
  usage({}),
]);
addPrefixScenario("prefix.unicode.cjk-tool-name", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    nowMs: T0 + 2_000,
    tools: [tool("读文件", "读文件", READ_SCHEMA), toolsBase()[1]],
  }),
  usage({}),
]);
// metaChanged 按 UTF-16 码元排序：😀(D83D DE00) 排在 U+FFFF 之前
addPrefixScenario("prefix.unicode.meta-key-order", [
  begin({ nowMs: T0, meta: [["profile", "p"], ["\uffff", "1"], ["😀", "2"]] }),
  usage({}),
  begin({ nowMs: T0 + 2_000, meta: [["profile", "p"], ["\uffff", "9"], ["😀", "8"]] }),
  usage({}),
]);

// ---- 11. system 拼接口径：join("\n") 相同但逐段不同 ------------------------
addPrefixScenario("prefix.key.joined-collision", [
  begin({ nowMs: T0, messages: [sys("a"), sys("b"), user("第一问")] }),
  usage({}),
  // join 之后同为 "a\nb" → 请求键相同，但逐段哈希不同：段名不给（Node 同款）
  begin({ nowMs: T0 + 2_000, messages: [sys("a\nb"), user("第二问")] }),
  usage({}),
]);
addPrefixScenario("prefix.key.empty-system-ignored", [
  begin({ nowMs: T0, messages: [sys(SYSTEM_BASELINE), sys(""), user("第一问")] }),
  usage({}),
  begin({ nowMs: T0 + 2_000, messages: [sys(SYSTEM_BASELINE), user("第二问")] }),
  usage({}),
]);

// ---- 12. TTL 边界：严格大于才算过期 ---------------------------------------
for (const [label, idleMs, cacheTtl] of [
  ["5m-exact", 300_000, "5m"],
  ["5m-over", 300_001, "5m"],
  ["1h-exact", 3_600_000, "1h"],
  ["1h-over", 3_600_001, "1h"],
]) {
  addPrefixScenario(`prefix.ttl.${label}`, [
    begin({ nowMs: T0 }),
    usage({ protocol: "anthropic-messages", model: "claude-sonnet-4-5" }),
    begin({ nowMs: T0 + idleMs }),
    usage({
      protocol: "anthropic-messages",
      model: "claude-sonnet-4-5",
      cacheTtl,
    }),
  ]);
}
addPrefixScenario("prefix.ttl.write-no-readback", [
  begin({ nowMs: T0 }),
  usage({ protocol: "anthropic-messages", model: "claude-sonnet-4-5" }),
  begin({ nowMs: T0 + 300_000 }),
  usage({
    protocol: "anthropic-messages",
    model: "claude-sonnet-4-5",
    cacheTtl: "5m",
    cacheWriteTokens: 5_000,
  }),
]);

// ---- 13. 空前缀 / 工具顺序 / 条数变化 -------------------------------------
addPrefixScenario("prefix.empty.no-system", [
  begin({ nowMs: T0, messages: [user("第一问")] }),
  usage({}),
  begin({ nowMs: T0 + 2_000, messages: [user("第二问")] }),
  usage({}),
]);
addPrefixScenario("prefix.empty.only-empty-system", [
  begin({ nowMs: T0, messages: [sys(""), user("第一问")], tools: [] }),
  usage({}),
  begin({ nowMs: T0 + 2_000, messages: [sys(""), user("第二问")], tools: [] }),
  usage({}),
]);
addPrefixScenario("prefix.empty.tools-only", [
  begin({ nowMs: T0, messages: [], tools: toolsBase() }),
  usage({}),
  begin({ nowMs: T0 + 2_000, messages: [], tools: toolsBase() }),
  usage({}),
]);
addPrefixScenario("prefix.tools.reordered", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ nowMs: T0 + 2_000, tools: toolsBase().reverse() }),
  usage({}),
]);
addPrefixScenario("prefix.tools.duplicate-name", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    nowMs: T0 + 2_000,
    tools: [...toolsBase(), tool("read_file", "读文件（第二份）", READ_SCHEMA)],
  }),
  usage({}),
]);

// ---- 14. 条数变化与下标变化同轮发生 ---------------------------------------
addPrefixScenario("prefix.system.count-and-index", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({
    nowMs: T0 + 2_000,
    messages: [
      sys(`${SYSTEM_BASELINE}\n改`),
      sys(SYSTEM_RULES),
      sys("## extra"),
      user("第二问"),
    ],
  }),
  usage({}),
]);

// ---- 15. 多轮混合（连续变更 / 变回原样） ---------------------------------
addPrefixScenario("prefix.long.mixed", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ nowMs: T0 + 2_000, ...changeKind("tools-add") }),
  usage({}),
  begin({ nowMs: T0 + 4_000, ...changeKind("system-0") }),
  usage({}),
  begin({ nowMs: T0 + 6_000, ...changeKind("tools-remove") }),
  usage({}),
  begin({ nowMs: T0 + 8_000 }),
  usage({}),
]);
addPrefixScenario("prefix.long.back-to-original", [
  begin({ nowMs: T0 }),
  usage({}),
  begin({ nowMs: T0 + 2_000, ...changeKind("system-0") }),
  usage({}),
  begin({ nowMs: T0 + 4_000 }),
  usage({}),
]);

// ---- 16. 模型分档：同一份观测换模型就换最小可缓存长度 ----------------------
addPrefixScenario("prefix.model.tiered", [
  begin({ nowMs: T0 }),
  usage({ protocol: "anthropic-messages", model: "claude-3-opus" }),
  // 同一份 3k 输入：opus 档（4096）低于粒度，sonnet-4 档（1024）已经该被判定
  begin({ nowMs: T0 + 2_000 }),
  usage({ protocol: "anthropic-messages", model: "claude-3-opus", inputTokens: 3_000 }),
  begin({ nowMs: T0 + 4_000 }),
  usage({ protocol: "anthropic-messages", model: "claude-sonnet-4-5", inputTokens: 3_000 }),
]);
addPrefixScenario("prefix.model.switch-keeps-baseline", [
  begin({ nowMs: T0 }),
  usage({ model: "deepseek-chat" }),
  begin({ nowMs: T0 + 2_000 }),
  usage({ model: "gpt-5.6" }),
]);

// ---------------------------------------------------------------------------
// 场景执行：把 runtime.ts 的簿记照抄一遍（判定全部交给 dist）
// ---------------------------------------------------------------------------

const TRAJECTORY_BASE = {
  sessionId: "cache-contract",
  turnId: null,
  roundId: "round",
  providerId: "contract-provider",
  model: "contract-model",
  protocol: "openai-chat-completions",
  promptVersion: { baseline: "contract", instructions: null, segments: [] },
};

/**
 * 一次请求的分段快照：system / 逐工具哈希借 `PromptTrajectoryRecorder`（与 runtime 的
 * `hash` 是同一个 sha1 截 16 位），工具块指纹借 `fingerprintTools`。
 */
function prefixFingerprint(modules, step) {
  const systemTexts = step.messages
    .filter((message) => message.role === "system" && message.content)
    .map((message) => message.content);
  const recorder = new modules.trajectory.PromptTrajectoryRecorder();
  const entry = recorder.record({
    ...TRAJECTORY_BASE,
    tools: step.tools,
    messages: systemTexts.map((text) => ({ role: "system", content: text })),
  });
  const joined = recorder.record({
    ...TRAJECTORY_BASE,
    tools: [],
    messages: [{ role: "system", content: systemTexts.join("\n") }],
  });
  const tools = modules.catalog.fingerprintTools(step.tools);
  const snapshot = {
    tools,
    system: entry.segments.map((segment) => segment.sha1),
    toolNames: step.tools.map((item) => item.function.name),
    toolHashes: entry.tools.map((item) => item.sha1),
    meta: Object.fromEntries(step.meta ?? []),
  };
  return { snapshot, key: `${tools}|${joined.segments[0].sha1}` };
}

/** ↔ `writeRequestMeta`：写入即最近使用，超限淘汰最旧（上限 16）。 */
function rememberBaseline(baseline, mapKey, entry) {
  baseline.delete(mapKey);
  baseline.set(mapKey, entry);
  while (baseline.size > 16) {
    const oldest = baseline.keys().next().value;
    baseline.delete(oldest);
  }
}

function runPrefixScenario(modules, scenario) {
  const baseline = new Map();
  const emitted = new Map();
  let current = null;
  let reasonOverrideValue = null;
  let lastBegin = null;
  const outputs = [];

  for (const step of scenario.steps) {
    if (step.kind === "begin") {
      const { snapshot, key } = prefixFingerprint(modules, step);
      const mapKey = `${step.sessionId}:${step.providerId}`;
      const previous = baseline.get(mapKey);
      const diff = modules.cache.diffPrefix(previous ? previous.snapshot : undefined, snapshot);
      const samePrefix = previous !== undefined && previous.key === key;
      const hadPrevious = previous !== undefined;
      const idleMs = previous ? step.nowMs - previous.at : 0;
      // 段名只在键真的变了时给：键没变就说明前缀没变
      const changedSegments =
        previous && previous.key !== key ? modules.cache.prefixChangeSegments(diff) : [];
      current = {
        sessionId: step.sessionId,
        providerId: step.providerId,
        key,
        samePrefix,
        hadPrevious,
        idleMs,
        changedSegments,
      };
      rememberBaseline(baseline, mapKey, { key, at: step.nowMs, snapshot });
      lastBegin = snapshot;
      outputs.push({ key, samePrefix, hadPrevious, idleMs, changedSegments, diff, snapshot });
      continue;
    }
    if (step.kind === "rebase") {
      const { snapshot, key } = prefixFingerprint(modules, step);
      const after = { ...snapshot, meta: lastBegin.meta };
      const changed =
        lastBegin.tools !== after.tools ||
        lastBegin.system.length !== after.system.length ||
        lastBegin.system.some((value, index) => value !== after.system[index]);
      if (changed) {
        rememberBaseline(baseline, `${step.sessionId}:${step.providerId}`, {
          key,
          at: step.nowMs,
          snapshot: after,
        });
        if (current) {
          current.key = key;
          current.changedSegments = ["plugin_rewrite"];
        }
      }
      outputs.push(changed);
      continue;
    }
    if (step.kind === "usage") {
      let output = null;
      if (
        current &&
        current.sessionId === step.sessionId &&
        current.providerId === step.providerId &&
        step.inputTokens !== undefined
      ) {
        const result = modules.cache.classifyCache(
          {
            protocol: step.protocol,
            ...(step.cacheTtl !== undefined ? { cacheTtl: step.cacheTtl } : {}),
            ...(step.cacheReadTokens !== undefined
              ? { cacheReadTokens: step.cacheReadTokens }
              : {}),
            ...(step.cacheWriteTokens !== undefined
              ? { cacheWriteTokens: step.cacheWriteTokens }
              : {}),
            inputTokens: step.inputTokens,
            prefixChanged: current.hadPrevious && !current.samePrefix,
            ...(current.changedSegments.length
              ? { changedSegments: current.changedSegments }
              : {}),
            hadSamePrefixBefore: current.samePrefix,
            idleMs: current.idleMs,
          },
          {
            minCacheableTokens: modules.cache.resolveMinCacheableTokens(
              step.protocol,
              step.model,
            ),
          },
        );
        let reason;
        if (current.hadPrevious && !current.samePrefix) {
          reason = reasonOverrideValue ?? result.reason;
          reasonOverrideValue = null;
        }
        const stateKey = `${step.sessionId}:${step.providerId}`;
        if (emitted.get(stateKey) !== result.state) {
          emitted.set(stateKey, result.state);
          reason = reason ?? result.reason;
        }
        output = {
          cacheState: result.state,
          ...(reason !== undefined ? { cacheReason: reason } : {}),
        };
      }
      outputs.push(output);
      continue;
    }
    if (step.kind === "switchSession") {
      // ↔ useSession / newSession：当前请求与已上报状态作废，基线保留
      current = null;
      emitted.clear();
      reasonOverrideValue = null;
      outputs.push(null);
      continue;
    }
    if (step.kind === "setReasonOverride") {
      reasonOverrideValue = step.reason;
      outputs.push(null);
      continue;
    }
    throw new Error(`unknown step kind ${step.kind}`);
  }
  return outputs;
}

async function loadPrefixModules() {
  const modules = {};
  for (const [name, file] of Object.entries(prefixModulePaths)) {
    modules[name] = await import(pathToFileURL(file).href);
  }
  for (const name of [
    "diffPrefix",
    "prefixChangeSegments",
    "classifyCache",
    "resolveMinCacheableTokens",
  ]) {
    if (modules.cache[name] === undefined) {
      throw new Error(`${prefixModulePaths.cache} 缺少导出 ${name}：先运行 \`pnpm build:agent\``);
    }
  }
  if (modules.catalog.fingerprintTools === undefined) {
    throw new Error(`${prefixModulePaths.catalog} 缺少导出 fingerprintTools`);
  }
  if (modules.trajectory.PromptTrajectoryRecorder === undefined) {
    throw new Error(`${prefixModulePaths.trajectory} 缺少导出 PromptTrajectoryRecorder`);
  }
  return modules;
}

/** 矩阵缩水、步骤数对不上、关键分支没覆盖，都在这里炸。 */
function assertPrefixMatrix(entries) {
  if (entries.length < MIN_PREFIX_CASES) {
    throw new Error(`前缀状态机用例只有 ${entries.length} 条，至少 ${MIN_PREFIX_CASES} 条`);
  }
  for (const entry of entries) {
    const steps = JSON.parse(entry.args[0]).steps;
    const outputs = JSON.parse(entry.output);
    if (outputs.length !== steps.length) {
      throw new Error(`${entry.name}: 输出 ${outputs.length} 条，步骤 ${steps.length} 条`);
    }
  }
  const joined = entries.map((entry) => entry.output).join("\n");
  for (const marker of [
    "plugin_rewrite",
    "prefix_changed:plugin_rewrite",
    "system_count",
    "system[0]",
    "system[1]",
    "tools[read_file]",
    "prefix_changed:tools",
    "first_request",
    "idle_exceeded_ttl",
    "write_no_readback",
    "below_cache_granularity",
    "not_reported",
  ]) {
    if (!joined.includes(marker)) throw new Error(`前缀矩阵缺少分支 ${marker}`);
  }
}

async function recordPrefix() {
  const modules = await loadPrefixModules();
  const recorded = prefixCases.map((scenario) => ({
    name: scenario.name,
    fn: "cacheDiagnostics",
    args: [JSON.stringify({ steps: scenario.steps })],
    output: JSON.stringify(runPrefixScenario(modules, scenario)),
  }));
  assertPrefixMatrix(recorded);
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    prefixCasesPath,
    `${JSON.stringify(
      {
        generatedBy: "scripts/rust-cache-contract.mjs",
        source: "dist/agent/cache-diagnostics.js",
        node: process.version,
        count: recorded.length,
        cases: recorded,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} prefix state cases to ` +
      path.relative(repoRoot, prefixCasesPath).split(path.sep).join("/"),
  );
}

async function checkPrefix() {
  const modules = await loadPrefixModules();
  let fixture;
  try {
    fixture = JSON.parse(await readFile(prefixCasesPath, "utf8"));
  } catch {
    throw new Error(`${prefixCasesPath} is missing: run \`node scripts/rust-cache-contract.mjs record\``);
  }
  assertPrefixMatrix(fixture.cases);
  const byName = new Map(fixture.cases.map((entry) => [entry.name, entry]));
  const drifted = [];
  for (const scenario of prefixCases) {
    const entry = byName.get(scenario.name);
    if (!entry) {
      drifted.push(`${scenario.name}: not recorded`);
      continue;
    }
    if (entry.args[0] !== JSON.stringify({ steps: scenario.steps })) {
      drifted.push(`${scenario.name}: steps changed`);
    }
    const actual = JSON.stringify(runPrefixScenario(modules, scenario));
    if (entry.output !== actual) {
      drifted.push(`${scenario.name}:\n  recorded ${entry.output}\n  actual   ${actual}`);
    }
  }
  const current = new Set(prefixCases.map((scenario) => scenario.name));
  for (const name of byName.keys()) {
    if (!current.has(name)) drifted.push(`${name}: case removed`);
  }
  if (drifted.length) {
    throw new Error(`prefix state contract drifted from dist (${drifted.length}):\n${drifted.join("\n")}`);
  }
  console.log(`prefix state contract matches the recording (${prefixCases.length} cases)`);
}

async function record() {
  const module = await loadModule();
  const recorded = cases.map((testCase) => ({
    name: testCase.name,
    fn: testCase.fn,
    args: testCase.args,
    output: JSON.stringify(evaluate(module, testCase)),
  }));
  assertMatrix(recorded);
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify(
      {
        generatedBy: "scripts/rust-cache-contract.mjs",
        source: "dist/agent/cache-diagnostics.js",
        node: process.version,
        count: recorded.length,
        cases: recorded,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} cache contract cases to ` +
      path.relative(repoRoot, fixturesDir).split(path.sep).join("/"),
  );
  await recordPrefix();
}

async function check() {
  const module = await loadModule();
  let fixture;
  try {
    fixture = JSON.parse(await readFile(casesPath, "utf8"));
  } catch {
    throw new Error(`${casesPath} is missing: run \`node scripts/rust-cache-contract.mjs record\``);
  }
  assertMatrix(fixture.cases);
  const byName = new Map(fixture.cases.map((entry) => [entry.name, entry]));
  const drifted = [];
  for (const testCase of cases) {
    const entry = byName.get(testCase.name);
    if (!entry) {
      drifted.push(`${testCase.name}: not recorded`);
      continue;
    }
    if (entry.fn !== testCase.fn) drifted.push(`${testCase.name}: fn changed`);
    if (JSON.stringify(entry.args) !== JSON.stringify(testCase.args)) {
      drifted.push(`${testCase.name}: args changed`);
    }
    const actual = JSON.stringify(evaluate(module, testCase));
    if (entry.output !== actual) {
      drifted.push(`${testCase.name}:\n  recorded ${entry.output}\n  actual   ${actual}`);
    }
  }
  const current = new Set(cases.map((testCase) => testCase.name));
  for (const name of byName.keys()) {
    if (!current.has(name)) drifted.push(`${name}: case removed`);
  }
  if (drifted.length) {
    throw new Error(`cache contract drifted from dist (${drifted.length}):\n${drifted.join("\n")}`);
  }
  console.log(`cache contract matches the recording (${cases.length} cases)`);
  await checkPrefix();
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-cache-contract.mjs <record|check>");
  process.exitCode = 1;
}
