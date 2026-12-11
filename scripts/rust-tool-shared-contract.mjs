#!/usr/bin/env node
/**
 * 工具层共享件 + 动态工具注册表的契约 fixtures（`meowcode-rs/fixtures/tool-shared/`）。
 *
 *   node scripts/rust-tool-shared-contract.mjs record   用 Node 录全部用例
 *   node scripts/rust-tool-shared-contract.mjs check    重跑并与 expected.json 比对
 *
 * 录制对象是 `src/agent/tools.ts`（`pnpm build:agent` 的产物 `dist/agent/tools.js`）。
 * 落盘路径带时间戳与随机后缀，录制时归一化成 `<stamp>` / `<id>` 占位符；
 * 动态工具一律用**假的 DynamicTool** 驱动，不连 MCP。
 *
 * 模块私有的函数（toolResult / searchDynamicTools / parseMemoryScope / isInsideToolOutput /
 * textFileProblem / clipDescription / rewrite* / fitDynamicDefinition / executeDynamicTool）
 * 只能通过导出的 `executeTool` / `registerDynamicTool` / `listDynamicToolDefinitions` 观察，
 * 所以录制脚本按「操作流」驱动：registry 是模块级单例，Node 侧只有一条时间线，
 * Rust 侧用同一个 `DynamicToolRegistry` 逐条重放。
 */
import { mkdir, mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tool-shared");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const tools = await load("dist/agent/tools.js");
const toolOutput = await load("dist/agent/tool-output.js");

// ---------------------------------------------------------------------------
// 归一化
// ---------------------------------------------------------------------------

/** 落盘文件名与提示文案里的时间戳 / 随机后缀换成占位符。 */
const normalize = (text) =>
  typeof text === "string"
    ? text
        .replace(/\d{4}-\d{2}-\d{2}T[\d-]+Z/g, "<stamp>")
        .replace(/-[0-9a-f]{8}\.log/g, "-<id>.log")
    : text;

const normalizeResult = (result) => {
  const out = { ...result };
  if (typeof out.output === "string") out.output = normalize(out.output);
  if (typeof out.spilled === "string") out.spilled = normalize(out.spilled);
  return out;
};

/** fixture 里 null 表示「不传这个参数」。 */
const orUndefined = (value) => (value === null ? undefined : value);

const repeat = (text, count) => text.repeat(count);

// ---------------------------------------------------------------------------
// 1. truncateOutput / truncateMiddle（纯函数矩阵）
// ---------------------------------------------------------------------------

const TEXTS = [
  "",
  "hello",
  "a",
  "abcd",
  "abcde",
  "line1\nline2\nline3",
  "crlf1\r\ncrlf2\r\ncrlf3",
  "lone\rcarriage",
  "中文",
  "中文中文中文",
  "😀",
  "a😀b",
  "mixed 中文 and ascii 😀 tail",
  "  leading and trailing  ",
  repeat("x", 40),
  repeat("x", 400),
  repeat("x", 1200),
  repeat("x", 12000),
  repeat("x", 12001),
  `${repeat("y", 11999)}中`,
  repeat("中", 10),
  repeat("中", 3000),
  repeat("中", 3001),
  `${repeat("中", 2000)}ab`,
  Array.from({ length: 200 }, (_, index) => `row ${index} ${repeat("z", 20)}`).join("\n"),
  Array.from({ length: 200 }, (_, index) => `行 ${index} ${repeat("字", 20)}`).join("\n"),
  `${repeat("head ", 50)}\n${repeat("body ", 400)}\n${repeat("tail ", 50)}`,
  `${repeat("a", 11998)}😀${repeat("b", 10)}`,
  "\n\n\n",
  "trailing\n",
  "\nleading",
];

const MAX_TOKEN_CHOICES = [null, 0, 1, 2, 10, 100, 1000, 2999, 3000, 3001, -1, 2.75];

function recordTruncateOutput() {
  return TEXTS.flatMap((text, textIndex) =>
    MAX_TOKEN_CHOICES.map((maxTokens) => {
      const result = tools.truncateOutput(text, orUndefined(maxTokens));
      return { textIndex, maxTokens, output: result.output, truncated: result.truncated };
    }),
  );
}

function recordTruncateMiddle() {
  return TEXTS.flatMap((text, textIndex) =>
    MAX_TOKEN_CHOICES.map((maxTokens) => {
      const result = tools.truncateMiddle(text, orUndefined(maxTokens));
      return {
        textIndex,
        maxTokens,
        output: result.output,
        truncated: result.truncated,
        omitted: result.omitted,
        lines: result.lines,
      };
    }),
  );
}

// ---------------------------------------------------------------------------
// 2. truncateWithSpill / degradeStructuredOutput（临时工作区 + 落盘内容）
// ---------------------------------------------------------------------------

async function withWorkspace(name, body) {
  const workspace = await mkdtemp(path.join(os.tmpdir(), `meow-tool-shared-${name}-`));
  try {
    return await body(workspace);
  } finally {
    await rm(workspace, { recursive: true, force: true });
  }
}

async function readSpilled(workspace, spilled) {
  if (!spilled) return null;
  // 动态工具自己带的 `spilled` 不一定对应真实文件（preexisting_spill 用例）
  return await readFile(path.join(workspace, ...spilled.split("/")), "utf8").catch(() => null);
}

async function recordTruncateWithSpill() {
  const cases = [
    { tool: "demo", text: "", maxTokens: null },
    { tool: "demo", text: "short output", maxTokens: null },
    { tool: "demo", text: repeat("x", 11999), maxTokens: null },
    { tool: "demo", text: repeat("x", 12000), maxTokens: null },
    { tool: "demo", text: repeat("x", 12001), maxTokens: null },
    { tool: "demo", text: repeat("x", 400), maxTokens: 100 },
    { tool: "demo", text: repeat("x", 400), maxTokens: 100.5 },
    { tool: "demo", text: repeat("中", 200), maxTokens: 100 },
    { tool: "demo", text: repeat("中", 200), maxTokens: 0 },
    { tool: "demo", text: repeat("中", 200), maxTokens: -5 },
    { tool: "demo", text: repeat("中", 200), maxTokens: 1 },
    { tool: "demo", text: repeat("a😀b", 50), maxTokens: 10 },
    { tool: "demo", text: repeat("line\n", 400), maxTokens: 200 },
    { tool: "grep", text: `${repeat("match ", 300)}\n... [truncated 5 of 9 tokens]`, maxTokens: 120 },
  ];
  const broken = [
    { tool: "demo", text: repeat("x", 400), maxTokens: null },
    { tool: "demo", text: repeat("中", 200), maxTokens: 50 },
  ];

  const run = async (workspace, item) => {
    const result = await tools.truncateWithSpill(
      workspace,
      item.tool,
      item.text,
      orUndefined(item.maxTokens),
    );
    return {
      tool: item.tool,
      text: item.text,
      maxTokens: item.maxTokens,
      breakPersist: item.breakPersist === true,
      output: normalize(result.output),
      truncated: result.truncated,
      spilled: result.spilled ? normalize(result.spilled) : null,
      spilledContent: await readSpilled(workspace, result.spilled),
    };
  };

  const normal = await withWorkspace("spill", async (workspace) => {
    const out = [];
    for (const item of cases) out.push(await run(workspace, item));
    return out;
  });
  const failed = await withWorkspace("spill-broken", async (workspace) => {
    // 把 `.meowcode` 换成一个普通文件：mkdir(recursive) 必然抛，走 `.catch(() => null)`
    await writeFile(path.join(workspace, ".meowcode"), "not a directory");
    const out = [];
    for (const item of broken) out.push(await run(workspace, { ...item, breakPersist: true }));
    return out;
  });
  return [...normal, ...failed];
}

const DEGRADE_OUTPUTS = [
  "",
  "tiny result",
  repeat("x", 7999),
  repeat("x", 8000),
  repeat("x", 8001),
  repeat("中", 2000),
  repeat("中", 2001),
  "body\n... [truncated 12 of 900 tokens]",
  "body\n... [truncated 12 of 900 tokens]\n... [no matches]",
  "body\n... [truncated 1 of 2 tokens]\n... [no matches]\n... [third]",
  "body\n... [middle]\n... [last]",
  "... [leading only]",
  "\n... [first]\n... [second]",
  "body\n... [no closing bracket",
  "body\n... [x]\r\n... [y]\r\n",
  "body\r\n... [crlf]",
  "body\n... []",
  "body\n... [a] b]",
  `${repeat("row\n", 4000)}... [truncated 3 of 4 tokens]`,
  `${repeat("行\n", 3000)}... [truncated 3 of 4 tokens]`,
  "body\n... [unterminated\n... [ok]",
  `${repeat("row\n", 4000)}... [first]\n... [second]\n... [third]`,
  `${repeat("row\n", 4000)}... [first]\nnot a notice\n... [third]`,
  `${repeat("行\n", 3000)}... [first]\n... [second]`,
  `${repeat("row\n", 4000)}... [first]`,
];

async function recordDegradeStructuredOutput() {
  const cases = DEGRADE_OUTPUTS.map((output) => ({ tool: "grep", output, spillText: null }));
  // spillText 与 output 不同 → alreadyCapped
  cases.push({ tool: "grep", output: "capped", spillText: "full text of the capped result" });
  cases.push({ tool: "grep", output: "same", spillText: "same" });
  cases.push({
    tool: "glob",
    output: "body\n... [notice]",
    spillText: "body\n... [notice]",
  });
  cases.push({
    tool: "glob",
    output: "capped\n... [truncated 3 of 4 tokens]",
    spillText: "full\n... [truncated 3 of 4 tokens]",
  });
  cases.push({ tool: "glob", output: "", spillText: "full text that is much longer" });
  cases.push({ tool: "glob", output: repeat("x", 9000), spillText: repeat("y", 50) });

  const broken = [
    { tool: "glob", output: repeat("x", 9000), spillText: null },
    { tool: "glob", output: "capped", spillText: "full text of the capped result" },
  ];

  const run = async (workspace, item) => {
    const result = await tools.degradeStructuredOutput(
      workspace,
      item.tool,
      item.output,
      orUndefined(item.spillText),
    );
    return {
      tool: item.tool,
      output: item.output,
      spillText: item.spillText,
      breakPersist: item.breakPersist === true,
      result: normalizeResult(result),
      spilledContent: await readSpilled(workspace, result.spilled),
    };
  };

  const normal = await withWorkspace("degrade", async (workspace) => {
    const out = [];
    for (const item of cases) out.push(await run(workspace, item));
    return out;
  });
  const failed = await withWorkspace("degrade-broken", async (workspace) => {
    await writeFile(path.join(workspace, ".meowcode"), "not a directory");
    const out = [];
    for (const item of broken) out.push(await run(workspace, { ...item, breakPersist: true }));
    return out;
  });
  return [...normal, ...failed];
}

// ---------------------------------------------------------------------------
// 3. textFileProblem（五种文案，经 read_file / write_file 观察）
// ---------------------------------------------------------------------------

async function recordTextFileProblem() {
  return await withWorkspace("textfile", async (workspace) => {
    await mkdir(path.join(workspace, "somedir"), { recursive: true });
    await writeFile(path.join(workspace, "bin.dat"), Buffer.from([0x61, 0x00, 0x62]));
    await writeFile(path.join(workspace, "latin1.txt"), Buffer.from([0x61, 0xc3, 0x28, 0x62]));
    await writeFile(path.join(workspace, "empty.txt"), "");
    await writeFile(path.join(workspace, "utf8.txt"), "héllo 中文\n");
    await writeFile(path.join(workspace, "huge.bin"), Buffer.alloc(4 * 1024 * 1024 + 1, 0x61));
    await writeFile(path.join(workspace, "exact.bin"), Buffer.alloc(4 * 1024 * 1024, 0x61));

    const read = async (target) =>
      await tools.executeTool("read_file", { path: target }, workspace, {});
    const write = async (target, content) =>
      await tools.executeTool("write_file", { path: target, content }, workspace, {});

    const probes = [
      { name: "somedir", reason: "directory", run: () => read("somedir") },
      { name: "bin.dat", reason: "binary", run: () => read("bin.dat") },
      { name: "latin1.txt", reason: "not-utf8", run: () => read("latin1.txt") },
      { name: "missing.txt", reason: "missing", run: () => read("missing.txt") },
      { name: "huge.bin", reason: "too-large", run: () => write("huge.bin", "x") },
      { name: "exact.bin", reason: "exact-limit", run: () => write("exact.bin", "x") },
      { name: "empty.txt", reason: "empty", run: () => read("empty.txt") },
      { name: "utf8.txt", reason: "utf8", run: () => read("utf8.txt") },
    ];

    const out = [];
    for (const probe of probes) {
      const result = await probe.run();
      const info = await stat(path.join(workspace, probe.name)).catch(() => null);
      out.push({
        name: probe.name,
        reason: probe.reason,
        output: result.output,
        ok: result.ok,
        size: info ? info.size : 0,
      });
    }
    return out;
  });
}

// ---------------------------------------------------------------------------
// 4. parseMemoryScope（经 memory_write 的 scope 报错观察）
// ---------------------------------------------------------------------------

async function recordMemoryScope() {
  const scopes = [
    "user",
    "project",
    "USER",
    "User",
    "user ",
    " user",
    "",
    "global",
    "session",
    "workspace",
    null,
    0,
    1,
    true,
    false,
    [],
    ["user"],
    {},
  ];
  return await withWorkspace("memory", async (workspace) => {
    const out = [];
    for (const scope of scopes) {
      const result = await tools.executeTool(
        "memory_write",
        { scope, name: "", description: "", content: "" },
        workspace,
        {},
      );
      out.push({
        scope,
        rejected: result.output.startsWith('memory_write requires scope "user" or "project".'),
      });
    }
    return out;
  });
}

// ---------------------------------------------------------------------------
// 5. isInsideToolOutput（经 read_file 是否落盘观察）
// ---------------------------------------------------------------------------

async function recordInsideToolOutput() {
  return await withWorkspace("inside", async (workspace) => {
    const big = Array.from({ length: 600 }, (_, index) => `row ${index} ${repeat("z", 40)}`).join(
      "\n",
    );
    const targets = [
      { path: "big.txt", allowOutside: false },
      { path: ".meowcode/tool-output/big.log", allowOutside: false },
      { path: ".meowcode/tool-output/sub/big.log", allowOutside: false },
      { path: ".meowcode/tool-outputX/big.log", allowOutside: false },
      { path: ".meowcode/big.log", allowOutside: false },
      { path: "sub/big.txt", allowOutside: false },
      { path: "./.meowcode/tool-output/./big.log", allowOutside: false },
      { path: "sub/../.meowcode/tool-output/big.log", allowOutside: false },
    ];
    for (const target of targets) {
      const file = path.resolve(workspace, target.path);
      await mkdir(path.dirname(file), { recursive: true });
      await writeFile(file, big);
    }

    const out = [];
    for (const target of targets) {
      const result = await tools.executeTool(
        "read_file",
        { path: target.path },
        workspace,
        { allowOutsideWorkspace: target.allowOutside },
      );
      out.push({
        path: target.path,
        allowOutside: target.allowOutside,
        spilled: result.spilled ? normalize(result.spilled) : null,
        inside: !result.spilled,
        ok: result.ok,
      });
    }

    // 工作区外：只能靠 allowOutsideWorkspace 读；词法 relative 得到一串 ..
    const outsideDir = await mkdtemp(path.join(os.tmpdir(), "meow-tool-shared-outside-"));
    await writeFile(path.join(outsideDir, "big.txt"), big);
    const outsideResult = await tools.executeTool(
      "read_file",
      { path: path.join(outsideDir, "big.txt") },
      workspace,
      { allowOutsideWorkspace: true },
    );
    out.push({
      path: "<outside>/big.txt",
      allowOutside: true,
      spilled: outsideResult.spilled ? normalize(outsideResult.spilled) : null,
      inside: !outsideResult.spilled,
      ok: outsideResult.ok,
    });
    await rm(outsideDir, { recursive: true, force: true });
    return out;
  });
}

// ---------------------------------------------------------------------------
// 6. 动态工具注册表 / tool_search / executeTool 分发（单条时间线）
// ---------------------------------------------------------------------------

const ERR = (message) => ({ __error: message });

function describeSignal(signal) {
  if (!signal) return null;
  return {
    aborted: signal.aborted,
    reason: signal.reason === undefined ? null : String(signal.reason),
    reasonMessage:
      signal.reason && typeof signal.reason.message === "string" ? signal.reason.message : null,
  };
}

function toThrown(value) {
  if (value && typeof value === "object" && typeof value.__error === "string") {
    return new Error(value.__error);
  }
  return value;
}

async function runBehavior(behavior, context) {
  if (behavior.kind === "return") return behavior.result;
  if (behavior.kind === "throw") throw toThrown(behavior.value);
  if (behavior.kind === "sleep") {
    await new Promise((resolve) => setTimeout(resolve, behavior.ms));
    return await runBehavior(behavior.then, context);
  }
  if (behavior.kind === "awaitAbort") {
    const { signal, observed } = context;
    if (!signal) {
      observed.signalAtAbort = null;
      return { output: "no-signal", ok: true };
    }
    await new Promise((resolve) => {
      if (signal.aborted) {
        resolve(undefined);
        return;
      }
      signal.addEventListener("abort", () => resolve(undefined), { once: true });
    });
    observed.signalAtAbort = describeSignal(signal);
    return await runBehavior(behavior.then, context);
  }
  throw new Error(`unknown behavior: ${behavior.kind}`);
}

function buildTool(spec, observations) {
  return {
    ...(spec.definition !== undefined ? { definition: spec.definition } : {}),
    ...(spec.requiresApproval !== undefined ? { requiresApproval: spec.requiresApproval } : {}),
    ...(spec.contract !== undefined ? { contract: spec.contract } : {}),
    async execute(input, workspace, options) {
      const signal = options?.signal;
      const observed = {
        inputIsUndefined: input === undefined,
        input: input === undefined ? null : input,
        workspace: "<workspace>",
        optionKeys: Object.keys(options ?? {}).sort(),
        allowOutsideWorkspace: options?.allowOutsideWorkspace ?? null,
        extraReadRoots: options?.extraReadRoots ?? null,
        sandbox: options?.sandbox ?? null,
        signalAtEntry: describeSignal(signal),
      };
      observations.push(observed);
      return await runBehavior(spec.behavior ?? { kind: "return", result: { output: "ok", ok: true } }, {
        input,
        workspace,
        options,
        signal,
        observed,
      });
    },
  };
}

function makeDefinition(name, description, properties, extra = {}) {
  return {
    type: "function",
    function: {
      name,
      description,
      parameters: { type: "object", properties: properties ?? {}, ...extra },
    },
  };
}

function longText(length, seed = "alpha beta gamma delta epsilon ") {
  return seed.repeat(Math.ceil(length / seed.length) + 1).slice(0, length);
}

function createFlow() {
  const steps = [];
  const observations = new Map();
  const push = (step) => {
    steps.push(step);
    return step;
  };
  const record = (name) => {
    const list = [];
    observations.set(name, list);
    return list;
  };

  return {
    steps,
    observations,
    version: () => push({ op: "version", expect: { version: tools.dynamicToolsVersion() } }),
    list: () =>
      push({
        op: "list",
        expect: {
          definitions: JSON.stringify(tools.listDynamicToolDefinitions()),
          deferred: tools.deferredDynamicToolNames(),
        },
      }),
    deferred: () =>
      push({ op: "deferred", expect: { deferred: tools.deferredDynamicToolNames() } }),
    has: (name) => push({ op: "has", name, expect: { result: tools.hasDynamicTool(name) } }),
    requiringApproval: (name) =>
      push({
        op: "requiringApproval",
        name,
        expect: { result: tools.isDynamicToolRequiringApproval(name) },
      }),
    contractOf: (name) =>
      push({ op: "contractOf", name, expect: { contract: tools.toolContractOf(name) ?? null } }),
    parallelSafe: (name) =>
      push({ op: "parallelSafe", name, expect: { result: tools.isToolParallelSafe(name) } }),
    promote: (name) =>
      push({
        op: "promote",
        name,
        expect: { result: tools.promoteDynamicTool(name), version: tools.dynamicToolsVersion() },
      }),
    unregister: (name) => {
      tools.unregisterDynamicTool(name);
      return push({
        op: "unregister",
        name,
        expect: {
          version: tools.dynamicToolsVersion(),
          has: tools.hasDynamicTool(name),
          deferred: tools.deferredDynamicToolNames(),
        },
      });
    },
    register: (name, spec) => {
      const observed = record(name);
      const tool = buildTool(spec, observed);
      let result = null;
      let thrown = null;
      try {
        result = tools.registerDynamicTool(name, tool);
      } catch (error) {
        thrown = error instanceof Error ? error.message : String(error);
      }
      return push({
        op: "register",
        name,
        spec,
        expect: { result, throws: thrown, version: tools.dynamicToolsVersion() },
      });
    },
    /** register → promote → list 取回被裁剪后的定义 → unregister（把固定表清空）。 */
    fit: (name, definition) => {
      const observed = record(name);
      const tool = buildTool({ definition }, observed);
      let result = null;
      let thrown = null;
      let list = null;
      try {
        result = tools.registerDynamicTool(name, tool);
        if (result.ok) {
          tools.promoteDynamicTool(name);
          list = JSON.stringify(tools.listDynamicToolDefinitions());
        }
      } catch (error) {
        thrown = error instanceof Error ? error.message : String(error);
      }
      if (result?.ok) tools.unregisterDynamicTool(name);
      return push({
        op: "fit",
        name,
        definition,
        expect: { result, throws: thrown, list, version: tools.dynamicToolsVersion() },
      });
    },
    search: async (args, workspace) =>
      push({
        op: "search",
        args,
        expect: {
          result: normalizeResult(await tools.executeTool("tool_search", args, workspace, {})),
        },
      }),
    execute: async (name, input, optionsSpec, workspace) => {
      const observed = observations.get(name) ?? [];
      const value = {};
      const spec = optionsSpec ?? {};
      if (spec.allowOutsideWorkspace !== undefined)
        value.allowOutsideWorkspace = spec.allowOutsideWorkspace;
      if (spec.extraReadRoots !== undefined) value.extraReadRoots = spec.extraReadRoots;
      if (spec.sandbox !== undefined) value.sandbox = spec.sandbox;
      if (spec.vision !== undefined) value.vision = spec.vision;
      if (spec.signal) {
        const controller = new AbortController();
        if (spec.signal.mode === "aborted") {
          controller.abort(toThrown(spec.signal.reason));
        } else if (spec.signal.mode === "abortAfterMs") {
          setTimeout(
            () => controller.abort(toThrown(spec.signal.reason)),
            spec.signal.ms,
          ).unref?.();
        }
        value.signal = controller.signal;
      }
      const before = observed.length;
      const result = await tools.executeTool(name, input, workspace, value);
      const spilledContent = await readSpilled(workspace, result.spilled);
      return push({
        op: "execute",
        name,
        input: input === undefined ? null : input,
        inputIsUndefined: input === undefined,
        optionsSpec: spec,
        expect: {
          result: normalizeResult(result),
          observed: observed.slice(before),
          spilledContent,
        },
      });
    },
  };
}

async function recordFlow() {
  return await withWorkspace("flow", async (workspace) => {
    const flow = createFlow();
    const { steps } = flow;
    const run = (name, input, optionsSpec) => flow.execute(name, input, optionsSpec, workspace);

    // ---- 基线 -------------------------------------------------------------
    flow.version();
    flow.list();
    flow.deferred();
    flow.has("alpha");

    // ---- 保留名 -----------------------------------------------------------
    for (const reserved of [
      "read_file",
      "write_file",
      "list_dir",
      "tool_search",
      "task",
      "update_plan",
      "admit",
      "browser_navigate",
      "browser_",
      "browser_anything",
      "run_command",
      "context_status",
    ]) {
      flow.register(reserved, {
        definition: makeDefinition(reserved, "reserved", {}),
        behavior: { kind: "return", result: { output: "x", ok: true } },
      });
    }
    flow.version();

    // ---- 基本注册 / 固定 / 契约 -------------------------------------------
    flow.register("alpha", {
      definition: makeDefinition("alpha", "Alpha tool for testing.", {
        q: { type: "string", description: "A query string." },
      }),
      behavior: { kind: "return", result: { output: "alpha ran", ok: true } },
    });
    flow.register("alpha", { definition: makeDefinition("alpha", "duplicate", {}) });
    flow.version();
    flow.has("alpha");
    flow.requiringApproval("alpha");
    flow.list();
    flow.promote("alpha");
    flow.promote("alpha");
    flow.promote("nope");
    flow.list();
    flow.contractOf("alpha");
    flow.contractOf("read_file");
    flow.contractOf("nope");
    flow.parallelSafe("alpha");
    flow.parallelSafe("read_file");
    flow.parallelSafe("write_file");
    flow.parallelSafe("nope");

    flow.register("beta", {
      definition: makeDefinition("beta", "Beta tool.", {}),
      requiresApproval: true,
      behavior: { kind: "return", result: { output: "beta ran", ok: true } },
    });
    flow.requiringApproval("beta");
    flow.requiringApproval("nope");

    flow.register("gamma", {
      definition: makeDefinition("gamma", "Gamma tool.", {}),
      contract: { readOnly: true, parallelSafe: true, sideEffects: "none", timeoutMs: 50 },
      behavior: { kind: "return", result: { output: "gamma ran", ok: true } },
    });
    flow.contractOf("gamma");
    flow.parallelSafe("gamma");

    flow.register("delta", {
      definition: makeDefinition("delta", "Delta tool.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none" },
      behavior: { kind: "return", result: { output: "delta ran", ok: true } },
    });
    flow.contractOf("delta");
    flow.parallelSafe("delta");

    flow.register("read_file", { definition: makeDefinition("read_file", "x", {}) });
    flow.contractOf("read_file");

    // ---- fit：描述裁剪档位 ------------------------------------------------
    const DESC_LENGTHS = [0, 5, 40, 41, 80, 120, 121, 240, 241, 400, 800, 1600, 3200];
    const PROP_LENGTHS = [0, 5, 30, 31, 60, 120, 121, 300];
    for (const descLength of DESC_LENGTHS) {
      for (const propLength of PROP_LENGTHS) {
        const name = `fit_${descLength}_${propLength}`;
        flow.fit(
          name,
          makeDefinition(
            name,
            longText(descLength),
            {
              first: { type: "string", description: longText(propLength, "prop one two three ") },
              second: { type: "number", description: longText(propLength, "prop four five six ") },
            },
            { required: ["first"], additionalProperties: false },
          ),
        );
      }
    }

    // 特殊形状
    flow.fit("fit_no_properties", makeDefinition("fit_no_properties", longText(2000), undefined));
    flow.fit("fit_empty_properties", {
      type: "function",
      function: {
        name: "fit_empty_properties",
        description: longText(2000),
        parameters: { type: "object", properties: {} },
      },
    });
    flow.fit("fit_no_parameters", {
      type: "function",
      function: { name: "fit_no_parameters", description: longText(2000) },
    });
    flow.fit("fit_no_function", { type: "function" });
    flow.fit("fit_missing_properties", {
      type: "function",
      function: {
        name: "fit_missing_properties",
        description: longText(2000),
        parameters: { type: "object" },
      },
    });
    flow.fit("fit_null_parameters", {
      type: "function",
      function: {
        name: "fit_null_parameters",
        description: longText(2000),
        parameters: null,
      },
    });
    flow.fit("fit_no_required", {
      type: "function",
      function: {
        name: "fit_no_required",
        description: longText(2000),
        parameters: { type: "object", properties: { a: { type: "string", description: "x" } } },
      },
    });
    flow.fit("fit_additional_true", {
      type: "function",
      function: {
        name: "fit_additional_true",
        description: longText(2000),
        parameters: {
          type: "object",
          properties: { a: { type: "string", description: longText(300) } },
          additionalProperties: true,
        },
      },
    });
    flow.fit("fit_additional_null", {
      type: "function",
      function: {
        name: "fit_additional_null",
        description: longText(2000),
        parameters: {
          type: "object",
          properties: { a: { type: "string", description: longText(300) } },
          additionalProperties: null,
        },
      },
    });
    flow.fit("fit_nested", {
      type: "function",
      function: {
        name: "fit_nested",
        description: longText(2000),
        parameters: {
          type: "object",
          properties: {
            outer: {
              type: "object",
              description: longText(300),
              properties: {
                inner: { type: "string", description: longText(300) },
                deeper: {
                  type: "object",
                  properties: { leaf: { type: "string", description: longText(300) } },
                },
              },
            },
            list: {
              type: "array",
              description: longText(300),
              items: {
                type: "object",
                description: longText(300),
                properties: { member: { type: "string", description: longText(300) } },
              },
            },
            weirdItems: { type: "array", description: longText(300), items: [1, 2, 3] },
            nullItems: { type: "array", description: longText(300), items: null },
            stringProp: { type: "string", description: longText(300), enum: ["a", "b"] },
            nonStringDesc: { type: "string", description: 42 },
            nullDesc: { type: "string", description: null },
            arrayProp: [{ type: "string", description: longText(300) }],
            nullProp: null,
            scalarProp: 7,
            boolProp: true,
          },
          required: ["outer", "list"],
          additionalProperties: false,
        },
      },
    });
    flow.fit("fit_whitespace", {
      type: "function",
      function: {
        name: "fit_whitespace",
        description: `  \n\t  ${longText(2000, "word   word\tword\nword ")}  \n `,
        parameters: {
          type: "object",
          properties: {
            a: { type: "string", description: `  \u00a0 ${longText(300)} \u00a0 ` },
            b: { type: "string", description: "\u3000\ufeff" + longText(300) },
          },
        },
      },
    });
    flow.fit("fit_no_space", {
      type: "function",
      function: {
        name: "fit_no_space",
        description: repeat("x", 2000),
        parameters: {
          type: "object",
          properties: { a: { type: "string", description: repeat("y", 300) } },
        },
      },
    });
    flow.fit("fit_cjk", {
      type: "function",
      function: {
        name: "fit_cjk",
        description: repeat("中文字符没有空格", 300),
        parameters: {
          type: "object",
          properties: { a: { type: "string", description: repeat("中文描述", 60) } },
        },
      },
    });
    flow.fit("fit_late_space", {
      type: "function",
      function: {
        name: "fit_late_space",
        description: `${repeat("a", 100)} ${repeat("b", 1900)}`,
        parameters: {
          type: "object",
          properties: {
            a: { type: "string", description: `${repeat("a", 100)} ${repeat("b", 200)}` },
          },
        },
      },
    });
    flow.fit("fit_early_space", {
      type: "function",
      function: {
        name: "fit_early_space",
        description: `ab ${repeat("c", 2000)}`,
        parameters: {
          type: "object",
          properties: { a: { type: "string", description: `ab ${repeat("c", 300)}` } },
        },
      },
    });
    flow.fit("fit_boundary_space", {
      type: "function",
      function: {
        name: "fit_boundary_space",
        description: `${repeat("a", 143)} ${repeat("b", 2000)}`,
        parameters: {
          type: "object",
          properties: {
            a: { type: "string", description: `${repeat("a", 71)} ${repeat("b", 300)}` },
          },
        },
      },
    });
    flow.fit("fit_name_mismatch", {
      type: "function",
      function: {
        name: "other_name",
        description: longText(2000),
        parameters: {
          type: "object",
          properties: { a: { type: "string", description: longText(300) } },
        },
      },
    });
    flow.fit("fit_extra_keys", {
      type: "function",
      extra: "kept",
      function: {
        name: "fit_extra_keys",
        description: longText(2000),
        strict: true,
        parameters: {
          type: "object",
          extraParam: 1,
          properties: { a: { type: "string", description: longText(300) } },
        },
      },
    });
    flow.fit("fit_tiny", makeDefinition("fit_tiny", "Tiny.", { a: { type: "string" } }));

    // ---- 注销 / 重新注册 --------------------------------------------------
    flow.unregister("alpha");
    flow.has("alpha");
    flow.list();
    flow.deferred();
    flow.register("alpha", {
      definition: makeDefinition("alpha", "Alpha re-registered.", {}),
      behavior: { kind: "return", result: { output: "alpha again", ok: true } },
    });
    flow.has("alpha");
    flow.unregister("nope");

    // ---- 始终可见的工具 ---------------------------------------------------
    for (const always of ["plugin_authoring_guide", "create_plugin", "create_skill"]) {
      flow.register(always, {
        definition: makeDefinition(always, `Always visible ${always}.`, {
          a: { type: "string", description: "field" },
        }),
        behavior: { kind: "return", result: { output: `${always} ran`, ok: true } },
      });
    }
    flow.list();
    flow.deferred();

    // ---- tool_search ------------------------------------------------------
    const QUERIES = [
      { query: "" },
      { query: "   " },
      { query: "!!!" },
      { query: "中文" },
      { query: null },
      { query: false },
      { query: 123 },
      { query: { a: 1 } },
      { query: [] },
      { query: "alpha" },
      { query: "ALPHA" },
      { query: "Alpha" },
      { query: "alpha beta" },
      { query: "beta" },
      { query: "gamma" },
      { query: "delta" },
      { query: "always" },
      { query: "visible" },
      { query: "plugin" },
      { query: "create" },
      { query: "skill" },
      { query: "guide" },
      { query: "tool" },
      { query: "ran" },
      { query: "nothing_matches_here" },
      { query: "zzzz" },
      { query: "a b c d e f" },
      { query: "_" },
      { query: "alpha_beta" },
      { query: "tool_search" },
      { query: "read_file" },
      { query: "create_plugin" },
      { query: "PLUGIN_AUTHORING_GUIDE" },
      { query: "é" },
      { query: "ß" },
      { query: "ALPHA beta GAMMA" },
    ];
    const LIMITS = [
      null,
      0,
      1,
      2,
      3,
      5,
      9,
      10,
      11,
      100,
      -1,
      -100,
      2.7,
      0.5,
      "3",
      "abc",
      "",
      true,
      false,
      [],
      [7],
      {},
    ];
    for (const args of QUERIES) await flow.search(args, workspace);
    for (const limit of LIMITS) {
      await flow.search({ query: "tool", limit }, workspace);
      await flow.search({ query: "alpha", limit }, workspace);
    }

    // ---- 排序：localeCompare("en") ----------------------------------------
    const SORT_NAMES = [
      "Zebra_tool",
      "apple_tool",
      "Apple_tool",
      "banana_tool",
      "Banana_tool",
      "cherry_tool",
      "_under_tool",
      "-dash-tool",
      "1number_tool",
      "10number_tool",
      "2number_tool",
      "élan_tool",
      "elan_tool",
      "中文_tool",
      "tool_中文",
      "tool tool",
      "tool-tool",
      "tool_tool",
      "TOOL",
      "tool",
    ];
    for (const name of SORT_NAMES) {
      flow.register(name, {
        definition: makeDefinition(name, `sortable ${name}`, {}),
        behavior: { kind: "return", result: { output: `${name} ran`, ok: true } },
      });
    }
    flow.list();
    await flow.search({ query: "tool", limit: 10 }, workspace);
    await flow.search({ query: "sortable", limit: 10 }, workspace);
    await flow.search({ query: "tool", limit: 25 }, workspace);
    await flow.search({ query: "number", limit: 10 }, workspace);
    await flow.search({ query: "中文", limit: 10 }, workspace);
    await flow.search({ query: "elan", limit: 10 }, workspace);
    await flow.search({ query: "tool", limit: 3 }, workspace);

    // 固定表 FIFO：连续提升 10 个，前 2 个被顶掉
    for (const name of SORT_NAMES.slice(0, 10)) flow.promote(name);
    flow.list();
    flow.deferred();

    // ---- executeTool 分发骨架 --------------------------------------------
    await run("alpha", { q: "hello" }, {});
    await run("alpha", null, { allowOutsideWorkspace: true });
    await run("alpha", undefined, {
      extraReadRoots: ["/tmp/a"],
      sandbox: "bypass",
      vision: true,
    });
    await run("alpha", { q: 1 }, { signal: { mode: "aborted", reason: ERR("parent gone") } });
    await run("alpha", { q: 1 }, { signal: { mode: "aborted", reason: null } });
    await run("alpha", { q: 1 }, { signal: { mode: "aborted", reason: "raw string reason" } });
    await run("alpha", { q: 1 }, { signal: { mode: "aborted", reason: 42 } });
    await run("alpha", { q: 1 }, { signal: { mode: "aborted", reason: { a: 1 } } });
    await run("alpha", { q: 1 }, { signal: { mode: "aborted", reason: [1, 2] } });
    await run("gamma", { q: 1 }, { signal: { mode: "aborted", reason: ERR("parent gone") } });

    // 抛错 / 非 Error 抛出
    const throwers = [
      ["thrower", ERR("boom from thrower")],
      ["thrower_string", "plain string"],
      ["thrower_number", 42],
      ["thrower_null", null],
      ["thrower_object", { a: 1 }],
      ["thrower_array", [1, null, 2]],
      ["thrower_bool", false],
    ];
    for (const [name, value] of throwers) {
      flow.register(name, {
        definition: makeDefinition(name, `Throws ${name}.`, {}),
        behavior: { kind: "throw", value },
      });
      await run(name, {}, {});
    }

    // 超时 / abort 语义
    flow.register("slow", {
      definition: makeDefinition("slow", "Slow tool.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none", timeoutMs: 30 },
      behavior: {
        kind: "sleep",
        ms: 400,
        then: { kind: "return", result: { output: "late", ok: true } },
      },
    });
    await run("slow", {}, {});
    flow.register("slow_zero", {
      definition: makeDefinition("slow_zero", "Zero timeout.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none", timeoutMs: 0 },
      behavior: { kind: "return", result: { output: "fast", ok: true } },
    });
    await run("slow_zero", {}, {});
    flow.register("slow_negative", {
      definition: makeDefinition("slow_negative", "Negative timeout.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none", timeoutMs: -5 },
      behavior: { kind: "return", result: { output: "fast", ok: true } },
    });
    await run("slow_negative", {}, {});
    flow.register("slow_no_timeout", {
      definition: makeDefinition("slow_no_timeout", "No timeout field.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none" },
      behavior: { kind: "return", result: { output: "fast", ok: true } },
    });
    await run("slow_no_timeout", {}, {});
    flow.register("slow_fraction", {
      definition: makeDefinition("slow_fraction", "Fractional timeout.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none", timeoutMs: 30.5 },
      behavior: {
        kind: "sleep",
        ms: 400,
        then: { kind: "return", result: { output: "late", ok: true } },
      },
    });
    await run("slow_fraction", {}, {});
    flow.register("abort_waiter", {
      definition: makeDefinition("abort_waiter", "Waits for abort.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none", timeoutMs: 40 },
      behavior: { kind: "awaitAbort", then: { kind: "throw", value: ERR("aborted by signal") } },
    });
    await run("abort_waiter", {}, {});
    flow.register("abort_waiter_no_timeout", {
      definition: makeDefinition("abort_waiter_no_timeout", "Waits for abort.", {}),
      behavior: {
        kind: "awaitAbort",
        then: { kind: "return", result: { output: "saw abort", ok: true } },
      },
    });
    await run("abort_waiter_no_timeout", {}, {
      signal: { mode: "abortAfterMs", ms: 30, reason: ERR("parent said stop") },
    });
    flow.register("abort_waiter_parent", {
      definition: makeDefinition("abort_waiter_parent", "Waits for parent abort.", {}),
      contract: { readOnly: true, parallelSafe: false, sideEffects: "none", timeoutMs: 5000 },
      behavior: {
        kind: "awaitAbort",
        then: { kind: "return", result: { output: "saw parent abort", ok: true } },
      },
    });
    await run("abort_waiter_parent", {}, {
      signal: { mode: "abortAfterMs", ms: 30, reason: ERR("parent said stop") },
    });
    await run("abort_waiter_parent", {}, { signal: { mode: "abortAfterMs", ms: 30 } });

    // 输出整形：动态结果过 truncateWithSpill
    flow.register("big_output", {
      definition: makeDefinition("big_output", "Huge output.", {}),
      behavior: {
        kind: "return",
        result: {
          output: repeat("x", 12001),
          ok: true,
          images: [{ data: "AAA", mimeType: "image/png" }],
        },
      },
    });
    await run("big_output", {}, {});
    flow.register("small_output", {
      definition: makeDefinition("small_output", "Small output.", {}),
      behavior: { kind: "return", result: { output: "tiny", ok: false } },
    });
    await run("small_output", {}, {});
    flow.register("preexisting_spill", {
      definition: makeDefinition("preexisting_spill", "Has spilled.", {}),
      behavior: {
        kind: "return",
        result: { output: "tiny", ok: true, spilled: "preexisting/path.log" },
      },
    });
    await run("preexisting_spill", {}, {});
    flow.register("truncated_flag", {
      definition: makeDefinition("truncated_flag", "Has truncated.", {}),
      behavior: { kind: "return", result: { output: "tiny", ok: true, truncated: true } },
    });
    await run("truncated_flag", {}, {});
    flow.register("extra_keys", {
      definition: makeDefinition("extra_keys", "Extra keys.", {}),
      behavior: {
        kind: "return",
        result: {
          ok: true,
          usage: { inputTokens: 1 },
          output: "body",
          readRange: { start: 1, end: 2, total: 3 },
        },
      },
    });
    await run("extra_keys", {}, {});

    // ---- 分发顺序 ---------------------------------------------------------
    flow.unregister("alpha");
    await run("alpha", {}, {});
    flow.register("alpha", {
      definition: makeDefinition("alpha", "Alpha again.", {}),
      behavior: { kind: "return", result: { output: "alpha third", ok: true } },
    });
    await run("alpha", {}, {});

    await run("definitely_unknown_tool", {}, {});
    await run("", {}, {});
    await run("TOOL_SEARCH", {}, {});
    await run("tool_search", { query: "alpha" }, {});
    await run("tool_search", {}, {});

    // ---- retired 名单上限 -------------------------------------------------
    const probeNames = Array.from({ length: 300 }, (_, index) =>
      `rc${String(index).padStart(3, "0")}`,
    );
    for (const name of probeNames) {
      flow.register(name, {
        definition: makeDefinition(name, "cap probe", {}),
        behavior: { kind: "return", result: { output: "x", ok: true } },
      });
    }
    for (const name of probeNames) tools.unregisterDynamicTool(name);
    const evicted = [];
    let retiredCount = 0;
    for (const name of probeNames) {
      const result = await tools.executeTool(name, {}, workspace, {});
      if (result.output.includes("temporarily unavailable")) retiredCount += 1;
      else evicted.push(name);
    }
    steps.push({
      op: "retiredCap",
      names: probeNames,
      expect: { retiredCount, evicted, version: tools.dynamicToolsVersion() },
    });

    return steps;
  });
}

// ---------------------------------------------------------------------------
// 录制
// ---------------------------------------------------------------------------

const expected = {
  constants: {
    toolOutputDir: toolOutput.TOOL_OUTPUT_DIR.split(path.sep).join("/"),
    builtinToolNames: tools.toolDefinitions.map((definition) => definition.function.name),
    admitName: tools.admitToolDefinition.function.name,
  },
  texts: TEXTS,
  truncateOutput: recordTruncateOutput(),
  truncateMiddle: recordTruncateMiddle(),
  truncateWithSpill: await recordTruncateWithSpill(),
  degradeStructuredOutput: await recordDegradeStructuredOutput(),
  textFileProblem: await recordTextFileProblem(),
  memoryScope: await recordMemoryScope(),
  insideToolOutput: await recordInsideToolOutput(),
  flow: await recordFlow(),
};

const command = process.argv[2] ?? "record";
if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  const text = `${JSON.stringify(expected, null, 2)}\n`;
  await writeFile(path.join(fixturesDir, "expected.json"), text, "utf8");
  console.log(`recorded tool-shared contract to meowcode-rs/fixtures/tool-shared/expected.json`);
  console.log(
    `cases: truncateOutput=${expected.truncateOutput.length} truncateMiddle=${expected.truncateMiddle.length} ` +
      `truncateWithSpill=${expected.truncateWithSpill.length} degrade=${expected.degradeStructuredOutput.length} ` +
      `textFileProblem=${expected.textFileProblem.length} memoryScope=${expected.memoryScope.length} ` +
      `insideToolOutput=${expected.insideToolOutput.length} flow=${expected.flow.length}`,
  );
  console.log(`total cases: ${
    expected.truncateOutput.length +
    expected.truncateMiddle.length +
    expected.truncateWithSpill.length +
    expected.degradeStructuredOutput.length +
    expected.textFileProblem.length +
    expected.memoryScope.length +
    expected.insideToolOutput.length +
    expected.flow.length
  }, bytes: ${text.length}`);
} else if (command === "check") {
  const stored = JSON.parse(await readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored) === JSON.stringify(expected);
  console.log(same ? "tool-shared recordings match Node" : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
