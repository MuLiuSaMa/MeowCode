#!/usr/bin/env node
/**
 * 薄回合循环（`src/agent/agent-loop.ts`）的宿主调用契约（`meowcode-rs/fixtures/agent-loop/`）。
 *
 *   ./node_modules/.bin/tsx scripts/rust-agent-loop-contract.mjs record   录制 cases.json + expected.json
 *   ./node_modules/.bin/tsx scripts/rust-agent-loop-contract.mjs check    重跑并与录制逐字节比对
 *   node scripts/rust-agent-loop-contract.mjs record                       自举：检测不到 TS loader 时改跑 tsx
 *
 * 为什么需要 tsx：`agent-loop.ts` 内部按 `./context.js` 的写法 import，只有 TS loader
 * 会把它重写到 `.ts`；纯 node 会在 `ERR_MODULE_NOT_FOUND` 上直接失败。脚本开头会先试
 * 一次动态 import，失败就把自己交给仓库里的 `tsx` 重跑（不依赖 npx 的网络解析）。
 *
 * 这一层钉的是**循环对宿主发出的调用序列**，不是最终文案：
 * - `events`：宿主每个回调/每个钩子被调用时追加的一条 `{"call": ...}` 记录，顺序即调用顺序；
 * - `summary`：与 `agent-loop.test.ts` 的 `LoopTrace` 同形的聚合视图（streams / 执行过的
 *   工具 / 回灌的消息 / 完成与错误 / 记账次数 / 压缩档位 / 重连）；
 * - `outcome`：`{completed:true}` 或 `{completed:false, threw:{name,message}}`。
 *
 * 假宿主的行为基准是 `agent-loop.test.ts` 里的 `createMockHost`，Rust 侧
 * `meow-agent-loop::fake::FakeHost` 是同一份规格的第二个实现，两边必须逐字节一致。
 * 两个刻意的实现细节：
 * 1. **只读执行器在 begin 与 end 之间让出一次**（`await Promise.resolve()`）：
 *    真并发才会出现 begin, begin, end, end 的交错，串行必然是 begin, end, begin, end；
 * 2. **写/任务执行器不让出**：它们在 Node 里就是同步跑完的 async 体；Rust 侧用
 *    `start_future` 让 task「创建即起跑」，两边的日志顺序才对得上。
 *
 * 时钟：Node 的循环直接调全局 `Date.now()`，录制期间整体换成脚本化时钟
 * （`state.clock`，每条 emit / 每次重连等待按脚本推进），Rust 侧由
 * `AgentLoopHost::now_ms` 提供同一个数字，速度/计时结果因此可逐字节比对。
 */
import { spawnSync } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const scriptPath = fileURLToPath(import.meta.url);
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "agent-loop");
const casesPath = path.join(fixturesDir, "cases.json");
const expectedPath = path.join(fixturesDir, "expected.json");
/** 录制脚本要求的最小覆盖量：矩阵缩水说明有人删了用例。 */
const MIN_CASES = 60;

const REAL_DATE_NOW = Date.now;

/* ────────────────────────── TS 自举 ────────────────────────── */

async function loadAgentLoop() {
  const url = pathToFileURL(path.join(repoRoot, "src", "agent", "agent-loop.ts")).href;
  try {
    return await import(url);
  } catch (error) {
    if (process.env.MEOW_AGENT_LOOP_TSX === "1") throw error;
    const cli = path.join(repoRoot, "node_modules", "tsx", "dist", "cli.mjs");
    const result = spawnSync(process.execPath, [cli, scriptPath, ...process.argv.slice(2)], {
      stdio: "inherit",
      env: { ...process.env, MEOW_AGENT_LOOP_TSX: "1" },
    });
    process.exit(result.status ?? 1);
  }
}

/* ────────────────────────── 用例构造工具 ────────────────────────── */

const PROVIDER = { id: "test", model: "m", baseUrl: "http://127.0.0.1", maxTokens: 8192 };

function hostConfig(overrides = {}) {
  return {
    provider: structuredClone(PROVIDER),
    initialMessages: [{ role: "user", content: "hi" }],
    tools: [],
    incremental: false,
    abortSignal: false,
    ...overrides,
  };
}

function toolDefinition(name) {
  return {
    type: "function",
    function: { name, description: "", parameters: { type: "object", properties: {} } },
  };
}

function toolCall(id, name, args = {}) {
  return { id, type: "function", function: { name, arguments: JSON.stringify(args) } };
}

function assistant(text, calls = []) {
  return {
    role: "assistant",
    content: text,
    ...(calls.length ? { tool_calls: calls } : {}),
  };
}

/** 一轮正常返回；`emits` / `advanceMs` 控制流回调与耗时。 */
function round(message, extra = {}) {
  return { message, ...extra };
}

/** 一轮 reject（断流）。 */
function failure(error, extra = {}) {
  return { error, ...extra };
}

function timeoutError(message = "Model stream stalled for 90s without data.") {
  return { kind: "timeout", message };
}

function requestError(status, body) {
  return { kind: "request", status, body };
}

function plainError(message) {
  return { kind: "error", message };
}

function delta(text, advanceMs = 0) {
  return { kind: "delta", text, advanceMs };
}

function thinking(text, advanceMs = 0) {
  return { kind: "thinking", text, advanceMs };
}

function progress(count, names, filePath, chars, advanceMs = 0) {
  return { kind: "progress", count, names, path: filePath, chars, advanceMs };
}

function completeCall(id, name) {
  return { kind: "toolCallComplete", id, name };
}

/* ────────────────────────── 假宿主（与 Rust fake 同构） ────────────────────────── */

function createFakeHost(testCase) {
  const config = testCase.host;
  const hooksConfig = testCase.hooks ?? {};
  const state = {
    events: [],
    script: [...testCase.script],
    clock: config.clockStart ?? 1_700_000_000_000,
    streams: 0,
    hookIndex: {
      beforeToolCall: 0,
      prepareNextTurn: 0,
      shouldStopAfterTurn: 0,
      takeSteer: 0,
      beforeTurnEnd: 0,
    },
    fallbackHop: 0,
    summary: {
      streams: [],
      streamMaxTokens: [],
      executedTools: [],
      executedReadOnly: [],
      executedTasks: [],
      pushedToolMessages: [],
      pushedUserMessages: [],
      pushedContextNotes: [],
      completed: [],
      errors: [],
      metrics: 0,
      escalateCalls: [],
      reconnects: [],
      reconnectWaits: [],
    },
  };

  const log = (event) => state.events.push(event);
  const abortedNow = () =>
    config.abortAfterStreams != null && state.streams >= config.abortAfterStreams;
  const advance = (ms) => {
    if (ms) state.clock += ms;
  };
  const snapshot = (value) => JSON.parse(JSON.stringify(value));
  const toolMessage = (call, content) => ({
    role: "tool",
    content,
    tool_call_id: call.id,
    name: call.function.name,
  });
  const messageText = (message, key) => {
    const value = message?.[key];
    return typeof value === "string" ? value : value == null ? "" : JSON.stringify(value);
  };
  const takeScripted = (key, index) => {
    const script = hooksConfig[key];
    const position = state.hookIndex[index];
    state.hookIndex[index] += 1;
    return script[position];
  };
  const verdictOf = (spec) => {
    if (spec === undefined || spec === null) return "none";
    return spec.block ? "block" : "pass";
  };

  const host = {
    /** 测试用：脚本化时钟读数（Date.now 的替身）。 */
    clock: () => state.clock,
    events: () => snapshot(state.events),
    summary: () => snapshot(state.summary),

    initialMessages: () => {
      log({ call: "initialMessages" });
      return config.initialMessages
        ? snapshot(config.initialMessages)
        : [{ role: "user", content: "hi" }];
    },
    provider: () => {
      log({ call: "provider" });
      return snapshot(config.provider);
    },
    tools: () => {
      const tools = snapshot(config.tools ?? []);
      log({
        call: "tools",
        count: tools.length,
        names: tools.map((tool) => tool.function?.name ?? ""),
      });
      return tools;
    },
    ...(config.toolCacheAnchor != null
      ? {
          toolCacheAnchor: () => {
            log({ call: "toolCacheAnchor", value: config.toolCacheAnchor });
            return config.toolCacheAnchor;
          },
        }
      : {}),
    usageAnchor: () => {
      const anchor = config.usageAnchor ?? null;
      log({ call: "usageAnchor", hit: anchor != null });
      return anchor;
    },
    aborted: () => {
      const aborted = abortedNow();
      log({ call: "aborted", result: aborted });
      return aborted;
    },
    abortSignal: () => {
      log({ call: "abortSignal", present: Boolean(config.abortSignal) });
      if (!config.abortSignal) return undefined;
      return { aborted: abortedNow() };
    },
    incremental: () => {
      log({ call: "incremental", enabled: Boolean(config.incremental) });
      return {
        enabled: Boolean(config.incremental),
        signature: config.incremental ? "sig-1" : "",
      };
    },
    ...(config.fallbackChain
      ? {
          fallbackProvider: (error) => {
            const eligible =
              error instanceof errorClasses.ProviderRequestError && error.status === 503;
            let next = null;
            if (eligible) {
              next = config.fallbackChain[state.fallbackHop] ?? null;
              state.fallbackHop += 1;
            }
            log({ call: "fallbackProvider", next: next?.id ?? null });
            return next;
          },
        }
      : {}),
    resolveRequestProvider: ({ maxTokens }) => {
      log({ call: "resolveRequestProvider", maxTokens });
      return { ...structuredClone(config.provider), maxTokens };
    },
    commitResponseChain: ({ responseId, messages }) => {
      log({
        call: "commitResponseChain",
        responseId: responseId ?? null,
        messageCount: messages.length,
      });
    },
    onRoundStart: () => {
      log({ call: "onRoundStart" });
    },
    onDelta: (text) => {
      log({ call: "onDelta", delta: text });
    },
    onThinking: (text) => {
      log({ call: "onThinking", delta: text });
    },
    onToolCallProgress: (item) => {
      log({
        call: "onToolCallProgress",
        count: item.count,
        names: item.names ?? null,
        path: item.path ?? null,
        chars: item.chars,
      });
    },
    onToolCallComplete: (call, messages) => {
      log({
        call: "onToolCallComplete",
        id: call.id ?? "",
        name: call.function?.name ?? "",
        messageCount: messages.length,
      });
    },
    stream: async (options) => {
      const snapshotMessages = snapshot(options.messages);
      const maxTokens = options.provider.maxTokens ?? null;
      state.streams += 1;
      state.summary.streams.push(snapshotMessages);
      state.summary.streamMaxTokens.push(options.provider.maxTokens ?? 0);
      log({
        call: "stream",
        providerId: options.provider.id ?? "",
        maxTokens,
        messages: snapshotMessages,
        tools: (options.tools ?? []).map((tool) => tool.function?.name ?? ""),
        toolCacheAnchor: options.toolCacheAnchor ?? null,
        signal: Boolean(options.signal),
      });
      const item = state.script.shift();
      if (!item) throw new Error("mock script exhausted");
      for (const emit of item.emits ?? []) {
        advance(emit.advanceMs ?? 0);
        if (emit.kind === "delta") options.onDelta(emit.text ?? "");
        else if (emit.kind === "thinking") options.onThinking?.(emit.text ?? "");
        else if (emit.kind === "progress") {
          const names = emit.names ?? undefined;
          options.onToolCall?.({
            count: emit.count ?? 0,
            ...(names ? { tool: names[names.length - 1], names } : {}),
            ...(emit.path != null ? { path: emit.path } : {}),
            chars: emit.chars ?? 0,
          });
        } else if (emit.kind === "toolCallComplete") {
          options.onToolCallComplete?.(toolCall(emit.id, emit.name, {}));
        }
      }
      advance(item.advanceMs ?? 0);
      if (item.error) throw errorFromScript(item.error);
      return {
        message: item.message,
        ...(item.responseId != null ? { responseId: item.responseId } : {}),
        ...(item.finishReason != null ? { finishReason: item.finishReason } : {}),
        ...(item.usage != null ? { usage: item.usage } : {}),
      };
    },
    persistAssistantMessage: async (message) => {
      log({
        call: "persistAssistantMessage",
        content: messageText(message, "content"),
        toolCallCount: message.tool_calls?.length ?? 0,
      });
    },
    recordUsage: async (usage, meta) => {
      log({
        call: "recordUsage",
        usage: snapshot(usage),
        tokensPerSecond: meta?.tokensPerSecond ?? null,
      });
    },
    onMessageComplete: (result) => {
      const content = messageText(result.message, "content");
      log({ call: "onMessageComplete", content });
      state.summary.completed.push(content);
    },
    onError: (message) => {
      log({ call: "onError", message });
      state.summary.errors.push(message);
    },
    onReconnect: (info) => {
      const entry = {
        phase: info.phase,
        attempt: info.attempt,
        maxAttempts: info.maxAttempts,
        ...(info.delayMs !== undefined ? { delayMs: info.delayMs } : {}),
        ...(info.reason !== undefined ? { reason: info.reason } : {}),
      };
      log({ call: "onReconnect", ...entry });
      state.summary.reconnects.push(entry);
    },
    waitForReconnect: async (delayMs, signal) => {
      advance(delayMs);
      log({ call: "waitForReconnect", delayMs, signal: Boolean(signal) });
      state.summary.reconnectWaits.push(delayMs);
    },
    persistMetrics: async (timing) => {
      log({
        call: "persistMetrics",
        startedAt: timing.startedAt,
        firstDeltaAt: timing.firstDeltaAt ?? null,
        lastSpeed: timing.lastSpeed ?? null,
      });
      state.summary.metrics += 1;
    },
    escalateOnOverflow: async (messages, stage) => {
      log({ call: "escalateOnOverflow", stage });
      state.summary.escalateCalls.push(stage);
      const append = config.escalateAppend ?? { role: "user", content: "[compacted]" };
      return {
        messages: [...snapshot(messages), structuredClone(append)],
        stage: config.escalateStage ?? 3,
      };
    },
    executeToolCall: async (call, messages) => {
      const name = call.function?.name ?? "";
      log({ call: "executeToolCall", id: call.id ?? "", name });
      state.summary.executedTools.push(name);
      const content = (config.failTools ?? []).includes(name) ? `error:${name}` : `ok:${name}`;
      const message = toolMessage(call, content);
      messages.push(message);
      return message;
    },
    executeTaskToolCall: async (call) => {
      const name = call.function?.name ?? "";
      log({ call: "executeTaskToolCall", id: call.id ?? "", name });
      state.summary.executedTasks.push(name);
      return toolMessage(call, "task done");
    },
    executeReadOnlyToolCall: async (call) => {
      const name = call.function?.name ?? "";
      log({ call: "executeReadOnlyToolCall.begin", id: call.id ?? "", name });
      state.summary.executedReadOnly.push(name);
      // 让出一次：并发批才会出现 begin, begin, end, end。
      await Promise.resolve();
      log({ call: "executeReadOnlyToolCall.end", id: call.id ?? "", name });
      return toolMessage(call, `ro:${name}`);
    },
    pushToolMessage: async (messages, message) => {
      log({
        call: "pushToolMessage",
        callId: message.tool_call_id ?? "",
        content: messageText(message, "content"),
      });
      messages.push(snapshot(message));
      state.summary.pushedToolMessages.push({
        callId: message.tool_call_id ?? "",
        content: messageText(message, "content"),
      });
    },
    earlyRun: (callId) => {
      const spec = config.earlyRuns?.[callId];
      log({ call: "earlyRun", callId, hit: spec != null });
      if (!spec) return undefined;
      return Promise.resolve({
        role: "tool",
        content: spec.content ?? "",
        tool_call_id: callId,
        name: spec.name ?? "",
      });
    },
    pushUserMessage: async (messages, content) => {
      log({ call: "pushUserMessage", content });
      messages.push({ role: "user", content });
      state.summary.pushedUserMessages.push(content);
    },
    pushContextNote: async (messages, content) => {
      log({ call: "pushContextNote", content });
      messages.push({ role: "user", content });
      state.summary.pushedContextNotes.push(content);
    },
    ...(config.isParallelSafe
      ? {
          isParallelSafe: (toolName) => {
            const result = config.isParallelSafe.includes(toolName);
            log({ call: "isParallelSafe", tool: toolName, result });
            return result;
          },
        }
      : {}),
    ...(config.turnBudget
      ? {
          turnBudget: () => {
            log({ call: "turnBudget", maxTokens: config.turnBudget.maxTokens ?? null });
            return config.turnBudget;
          },
        }
      : {}),
  };

  host.onToolBlocked = (call, message) => {
    log({
      call: "onToolBlocked",
      callId: call.id ?? "",
      content: messageText(message, "content"),
    });
  };

  const hooks = {};
  if (hooksConfig.beforeToolCall) {
    hooks.beforeToolCall = async (call) => {
      const spec = takeScripted("beforeToolCall", "beforeToolCall");
      log({
        call: "beforeToolCall",
        callId: call.id ?? "",
        name: call.function?.name ?? "",
        verdict: verdictOf(spec),
        reason: spec?.reason ?? null,
      });
      return spec ?? undefined;
    };
  }
  if (hooksConfig.afterToolCall) {
    hooks.afterToolCall = async (call, message) => {
      log({
        call: "afterToolCall",
        callId: call.id ?? "",
        content: messageText(message, "content"),
      });
    };
  }
  if (hooksConfig.prepareNextTurn) {
    hooks.prepareNextTurn = async (messages) => {
      const append = takeScripted("prepareNextTurn", "prepareNextTurn");
      log({
        call: "prepareNextTurn",
        messageCount: messages.length,
        nextCount: append?.length ?? null,
      });
      if (!append) return undefined;
      return [...messages, ...structuredClone(append)];
    };
  }
  if (hooksConfig.shouldStopAfterTurn) {
    hooks.shouldStopAfterTurn = async () => {
      const result = takeScripted("shouldStopAfterTurn", "shouldStopAfterTurn") ?? false;
      log({ call: "shouldStopAfterTurn", result });
      return result;
    };
  }
  if (hooksConfig.takeSteer) {
    hooks.takeSteer = async () => {
      const steer = takeScripted("takeSteer", "takeSteer");
      log({ call: "takeSteer", steer: steer ?? null });
      return steer ?? undefined;
    };
  }
  if (hooksConfig.beforeTurnEnd) {
    hooks.beforeTurnEnd = async (input) => {
      const spec = takeScripted("beforeTurnEnd", "beforeTurnEnd");
      log({
        call: "beforeTurnEnd",
        stopHookActive: input.stopHookActive,
        stopBlocks: input.stopBlocks,
        maxStopBlocks: input.maxStopBlocks,
        verdict: verdictOf(spec),
        reason: spec?.reason ?? null,
      });
      return spec ?? undefined;
    };
  }
  host.hooks = hooks;

  return host;
}

/** 由 main() 注入的真实错误类（`src/agent/provider-error.ts`）。 */
const errorClasses = { ProviderRequestError: null, ProviderTimeoutError: null };

function errorFromScript(spec) {
  // 用真实类：`isContextOverflow` 的 `instanceof ProviderRequestError` 分支、
  // `providerErrorKind` 读的 `kind` 字段，都必须与生产路径完全一致。
  if (spec.kind === "request") {
    return new errorClasses.ProviderRequestError(spec.status, spec.body ?? "");
  }
  if (spec.kind === "timeout") {
    return new errorClasses.ProviderTimeoutError(spec.message ?? "");
  }
  if (spec.kind === "abort") {
    return new DOMException(spec.message || "Aborted", "AbortError");
  }
  return new Error(spec.message ?? "");
}

/* ────────────────────────── 跑一条用例 ────────────────────────── */

async function runCase(testCase, runAgentLoop) {
  const host = createFakeHost(testCase);
  // 循环里的 Date.now() 换成脚本化时钟；每条用例前后成对恢复。
  Date.now = () => host.clock();
  let outcome;
  try {
    await runAgentLoop(host);
    outcome = { completed: true };
  } catch (error) {
    outcome = {
      completed: false,
      threw: {
        name: error?.name ?? "Error",
        message: error?.message ?? String(error),
      },
    };
  } finally {
    Date.now = REAL_DATE_NOW;
  }
  return {
    name: testCase.name,
    events: JSON.stringify(host.events()),
    summary: JSON.stringify(host.summary()),
    outcome: JSON.stringify(outcome),
  };
}

/* ────────────────────────── 用例矩阵 ────────────────────────── */

function buildCases() {
  const readRound = (id, name, args = {}) => round(assistant("", [toolCall(id, name, args)]));
  const doneRound = (text = "done") => round(assistant(text));

  return [
    /* 单轮无工具 */
    {
      name: "text.single-round",
      host: hostConfig(),
      script: [round(assistant("hello"))],
    },
    {
      name: "text.with-usage-speed",
      host: hostConfig(),
      script: [
        round(assistant("hello"), {
          usage: { inputTokens: 100, outputTokens: 40 },
          emits: [delta("hello", 1000)],
          advanceMs: 1000,
        }),
      ],
    },
    {
      name: "text.speed-below-threshold",
      host: hostConfig(),
      script: [
        round(assistant("hi"), {
          usage: { inputTokens: 10, outputTokens: 5 },
          emits: [delta("hi", 0)],
          advanceMs: 10,
        }),
      ],
    },
    {
      name: "text.response-id-incremental",
      host: hostConfig({ incremental: true }),
      script: [
        round(assistant("", [toolCall("r1", "read_file")]), { responseId: "resp-1" }),
        round(assistant("done"), { responseId: "resp-2" }),
      ],
    },
    {
      name: "text.thinking-sets-first-delta",
      host: hostConfig(),
      script: [
        round(assistant("done"), {
          usage: { inputTokens: 0, outputTokens: 10 },
          emits: [thinking("hmm", 200)],
          advanceMs: 300,
        }),
      ],
    },
    {
      name: "text.empty-content",
      host: hostConfig(),
      script: [round({ role: "assistant" })],
    },
    /* 工具批 */
    {
      name: "tools.write-single",
      host: hostConfig({ tools: [toolDefinition("edit_file")] }),
      script: [readRound("c1", "edit_file", { path: "a.ts" }), doneRound()],
    },
    {
      name: "tools.write-serial-two",
      host: hostConfig(),
      script: [
        round(assistant("", [toolCall("c1", "edit_file"), toolCall("c2", "write_file")])),
        doneRound(),
      ],
    },
    {
      name: "tools.readonly-two-concurrent",
      host: hostConfig(),
      script: [
        round(assistant("", [toolCall("r1", "read_file"), toolCall("r2", "grep")])),
        doneRound(),
      ],
    },
    {
      name: "tools.readonly-three-concurrent",
      host: hostConfig(),
      script: [
        round(
          assistant("", [
            toolCall("r1", "read_file"),
            toolCall("r2", "grep"),
            toolCall("r3", "glob"),
          ]),
        ),
        doneRound(),
      ],
    },
    {
      name: "tools.mixed-write-then-read-serial",
      host: hostConfig(),
      script: [
        round(assistant("", [toolCall("c1", "edit_file"), toolCall("r1", "read_file")])),
        doneRound(),
      ],
    },
    {
      name: "tools.mixed-with-early-run",
      host: hostConfig({
        earlyRuns: { r1: { name: "read_file", content: "early:read_file" } },
      }),
      script: [
        round(assistant("", [toolCall("c1", "edit_file"), toolCall("r1", "read_file")])),
        doneRound(),
      ],
    },
    {
      name: "tools.is-parallel-safe-allow",
      host: hostConfig({ isParallelSafe: ["mcp__demo__read"] }),
      script: [
        round(
          assistant("", [
            toolCall("m1", "mcp__demo__read"),
            toolCall("m2", "mcp__demo__read"),
          ]),
        ),
        doneRound(),
      ],
    },
    {
      name: "tools.is-parallel-safe-deny",
      host: hostConfig({ isParallelSafe: [] }),
      script: [
        round(assistant("", [toolCall("r1", "read_file"), toolCall("r2", "read_file")])),
        doneRound(),
      ],
    },
    {
      name: "tools.failure-feedback",
      host: hostConfig({ failTools: ["edit_file"] }),
      script: [readRound("c1", "edit_file"), doneRound("recovered")],
    },
    {
      name: "tools.blocked-before-call",
      host: hostConfig(),
      hooks: { beforeToolCall: [{ block: true, reason: "admission required" }] },
      script: [readRound("c1", "edit_file"), doneRound("stopped")],
    },
    {
      name: "tools.blocked-readonly",
      host: hostConfig(),
      hooks: { beforeToolCall: [{ block: true, reason: "read not allowed" }] },
      script: [
        round(assistant("", [toolCall("r1", "read_file"), toolCall("r2", "grep")])),
        doneRound(),
      ],
    },
    {
      name: "tools.after-tool-call-hook",
      host: hostConfig(),
      hooks: { afterToolCall: true },
      script: [readRound("c1", "edit_file"), doneRound()],
    },
    {
      name: "tools.task-basic",
      host: hostConfig(),
      script: [round(assistant("", [toolCall("t1", "task", { description: "x" })])), doneRound()],
    },
    {
      name: "tools.task-update-plan-order",
      host: hostConfig(),
      script: [
        round(
          assistant("", [
            toolCall("t1", "task", { description: "x" }),
            toolCall("p1", "update_plan"),
          ]),
        ),
        doneRound(),
      ],
    },
    {
      name: "tools.task-blocked",
      host: hostConfig(),
      hooks: {
        beforeToolCall: [{ block: true, reason: "task not allowed" }],
        afterToolCall: true,
      },
      script: [round(assistant("", [toolCall("t1", "task")])), doneRound("stopped")],
    },
    {
      name: "tools.task-two-concurrent",
      host: hostConfig(),
      hooks: { afterToolCall: true },
      script: [
        round(assistant("", [toolCall("t1", "task"), toolCall("t2", "task")])),
        doneRound(),
      ],
    },
    {
      name: "tools.aborted-serial",
      host: hostConfig({ abortAfterStreams: 1 }),
      script: [
        round(assistant("", [toolCall("c1", "edit_file"), toolCall("c2", "write_file")])),
        doneRound("stopped"),
      ],
    },
    {
      name: "tools.aborted-task",
      host: hostConfig({ abortAfterStreams: 1 }),
      script: [round(assistant("", [toolCall("t1", "task")])), doneRound("stopped")],
    },
    {
      name: "tools.aborted-update-plan",
      host: hostConfig({ abortAfterStreams: 1 }),
      script: [
        round(
          assistant("", [
            toolCall("t1", "task"),
            toolCall("p1", "update_plan"),
            toolCall("r1", "read_file"),
          ]),
        ),
        doneRound("stopped"),
      ],
    },
    {
      name: "tools.early-run-readonly-batch",
      host: hostConfig({ earlyRuns: { r1: { name: "read_file", content: "early:read_file" } } }),
      script: [
        round(assistant("", [toolCall("r1", "read_file"), toolCall("r2", "grep")])),
        doneRound(),
      ],
    },
    {
      name: "tools.tool-cache-anchor",
      host: hostConfig({ toolCacheAnchor: 3, tools: [toolDefinition("read_file")] }),
      script: [readRound("r1", "read_file"), doneRound()],
    },
    /* 断流重连 */
    {
      name: "retry.timeout-recovers",
      host: hostConfig(),
      script: [failure(timeoutError()), doneRound()],
    },
    {
      name: "retry.fetch-failed-recovers",
      host: hostConfig(),
      script: [failure(plainError("fetch failed")), doneRound()],
    },
    {
      name: "retry.no-retry-after-delta",
      host: hostConfig(),
      script: [failure(timeoutError("stalled"), { emits: [delta("partial")] }), doneRound()],
    },
    {
      name: "retry.no-retry-after-tool-call",
      host: hostConfig(),
      script: [
        failure(timeoutError("stalled"), { emits: [completeCall("c1", "read_file")] }),
        doneRound(),
      ],
    },
    {
      name: "retry.exhausted",
      host: hostConfig(),
      script: Array.from({ length: 5 }, () => failure(timeoutError("stalled"))),
    },
    {
      name: "retry.aborted-mid-stream",
      host: hostConfig({ abortAfterStreams: 1 }),
      script: [failure(timeoutError("stalled"))],
    },
    {
      name: "retry.rate-limit-not-reconnectable",
      host: hostConfig(),
      script: [failure(requestError(429, "rate limited"))],
    },
    {
      name: "retry.network-reset-recovers",
      host: hostConfig(),
      script: [failure(plainError("socket hang up ECONNRESET")), doneRound()],
    },
    /* 溢出 / 预算 / 裁剪 */
    {
      name: "overflow.escalate-once",
      host: hostConfig(),
      script: [failure(requestError(413, "payload too large")), doneRound("recovered")],
    },
    {
      name: "overflow.escalate-exhausted",
      host: hostConfig({ escalateStage: 3 }),
      script: [failure(requestError(413, "payload too large")), failure(requestError(413, "still too large"))],
    },
    {
      name: "overflow.false-positive-guard",
      host: hostConfig({
        provider: { ...PROVIDER, contextWindow: 200_000 },
      }),
      script: [failure(requestError(413, "payload too large"))],
    },
    {
      name: "overflow.budget-rebase",
      host: hostConfig({ turnBudget: { maxTokens: 50_000 } }),
      script: [
        round(assistant("", [toolCall("c1", "read_file")]), { usage: { inputTokens: 40_000 } }),
        failure(requestError(413, "payload too large")),
        round(assistant("", [toolCall("c2", "read_file")]), { usage: { inputTokens: 40_000 } }),
        round(assistant("recovered"), { usage: { inputTokens: 40_000 } }),
      ],
    },
    {
      name: "budget.hard-stop",
      host: hostConfig({ turnBudget: { maxTokens: 1000 } }),
      script: [
        round(assistant("", [toolCall("c1", "read_file")]), { usage: { inputTokens: 2000 } }),
      ],
    },
    {
      name: "budget.unlimited",
      host: hostConfig({ turnBudget: {} }),
      script: [
        round(assistant("", [toolCall("c1", "read_file")]), { usage: { inputTokens: 10_000_000 } }),
        round(assistant("done"), { usage: { inputTokens: 10_000_000 } }),
      ],
    },
    {
      name: "context.prompt-too-large",
      host: hostConfig({
        provider: { ...PROVIDER, contextWindow: 3000 },
        initialMessages: [{ role: "user", content: "x".repeat(20_000) }],
      }),
      script: [],
    },
    {
      name: "context.trim-then-clamp",
      host: hostConfig({
        provider: { ...PROVIDER, contextWindow: 9000 },
        initialMessages: [
          { role: "system", content: "sys" },
          { role: "user", content: "y".repeat(20_000) },
          { role: "assistant", content: "ok" },
          { role: "user", content: "hi" },
        ],
      }),
      script: [doneRound()],
    },
    /* 交替循环护栏 */
    {
      name: "guard.alternating-reminder",
      host: hostConfig(),
      script: [
        round(
          assistant("", [
            toolCall("a1", "read_file", { path: "a" }),
            toolCall("b1", "read_file", { path: "b" }),
          ]),
        ),
        round(
          assistant("", [
            toolCall("a2", "read_file", { path: "a" }),
            toolCall("b2", "read_file", { path: "b" }),
          ]),
        ),
        round(assistant("", [toolCall("a3", "read_file", { path: "a" })])),
        doneRound(),
      ],
    },
    {
      name: "guard.write-clears-window",
      host: hostConfig(),
      script: [
        readRound("a1", "read_file", { path: "a" }),
        readRound("a2", "read_file", { path: "a" }),
        readRound("e1", "edit_file", { path: "a" }),
        readRound("a3", "read_file", { path: "a" }),
        readRound("a4", "read_file", { path: "a" }),
        doneRound(),
      ],
    },
    {
      name: "guard.adjacent-duplicate-not-counted",
      host: hostConfig(),
      script: [
        readRound("a1", "read_file", { path: "a" }),
        readRound("a2", "read_file", { path: "a" }),
        readRound("a3", "read_file", { path: "a" }),
        readRound("a4", "read_file", { path: "a" }),
        doneRound(),
      ],
    },
    {
      name: "guard.key-order-same-signature",
      host: hostConfig(),
      script: [
        readRound("a1", "read_file", { path: "a", offset: 1 }),
        readRound("g1", "grep", { pattern: "x" }),
        readRound("a2", "read_file", { offset: 1, path: "a" }),
        readRound("g2", "grep", { pattern: "x" }),
        readRound("a3", "read_file", { path: "a", offset: 1 }),
        doneRound(),
      ],
    },
    /* 输出上限续写 */
    {
      name: "length.recover-once",
      host: hostConfig(),
      script: [
        round(assistant("part one"), { finishReason: "length" }),
        round(assistant(" part two")),
      ],
    },
    {
      name: "length.recover-exhausted",
      host: hostConfig(),
      script: [
        round(assistant("a"), { finishReason: "length" }),
        round(assistant("b"), { finishReason: "length" }),
        round(assistant("c"), { finishReason: "length" }),
        round(assistant("d"), { finishReason: "length" }),
      ],
    },
    {
      name: "length.truncated-tool-call",
      host: hostConfig(),
      script: [
        round(assistant("", [toolCall("c1", "edit_file")]), { finishReason: "length" }),
        doneRound(),
      ],
    },
    {
      name: "length.truncated-tool-call-exhausted",
      host: hostConfig(),
      script: Array.from({ length: 4 }, () =>
        round(assistant("", [toolCall("c1", "edit_file")]), { finishReason: "length" }),
      ),
    },
    {
      name: "length.steer-on-truncated",
      host: hostConfig(),
      hooks: { takeSteer: ["keep going"] },
      script: [
        round(assistant("a"), { finishReason: "length" }),
        round(assistant("b")),
        round(assistant("c")),
      ],
    },
    /* turn_stop / steer / 钩子 */
    {
      name: "stop.block-then-pass",
      host: hostConfig(),
      hooks: {
        beforeTurnEnd: [{ block: true, reason: "run the tests first" }, { block: false }],
      },
      script: [round(assistant("done?")), round(assistant("really done"))],
    },
    {
      name: "stop.block-exceeds",
      host: hostConfig(),
      hooks: { beforeTurnEnd: Array.from({ length: 5 }, () => ({ block: true, reason: "keep going" })) },
      script: [
        round(assistant("a")),
        round(assistant("b")),
        round(assistant("c")),
        round(assistant("d")),
        round(assistant("e")),
      ],
    },
    {
      name: "stop.pass-through",
      host: hostConfig(),
      hooks: { beforeTurnEnd: [null] },
      script: [round(assistant("fine"))],
    },
    {
      name: "stop.active-flag",
      host: hostConfig(),
      hooks: {
        beforeTurnEnd: [
          { block: true, reason: "need more" },
          { block: false },
        ],
      },
      script: [round(assistant("a")), round(assistant("b"))],
    },
    {
      name: "steer.continue",
      host: hostConfig(),
      hooks: { takeSteer: ["do more"] },
      script: [round(assistant("done?")), round(assistant("really done"))],
    },
    {
      name: "steer.empty-ignored",
      host: hostConfig(),
      hooks: { takeSteer: [""] },
      script: [round(assistant("fine"))],
    },
    {
      name: "hook.should-stop-after-turn",
      host: hostConfig(),
      hooks: { shouldStopAfterTurn: [true] },
      script: [readRound("c1", "edit_file")],
    },
    {
      name: "hook.prepare-next-turn",
      host: hostConfig(),
      hooks: { prepareNextTurn: [[{ role: "user", content: "[workflow]" }]] },
      script: [readRound("r1", "grep"), doneRound()],
    },
    /* 服务商故障转移 */
    {
      name: "fallback.503-switch",
      host: hostConfig({
        fallbackChain: [{ id: "backup", model: "m2", baseUrl: "http://127.0.0.1" }],
      }),
      script: [failure(requestError(503, "service unavailable")), doneRound("recovered")],
    },
    {
      name: "fallback.401-no-switch",
      host: hostConfig({
        fallbackChain: [{ id: "backup", model: "m2", baseUrl: "http://127.0.0.1" }],
      }),
      script: [failure(requestError(401, "invalid api key"))],
    },
    {
      name: "fallback.overflow-priority",
      host: hostConfig({
        fallbackChain: [{ id: "backup", model: "m2", baseUrl: "http://127.0.0.1" }],
      }),
      script: [
        failure(
          requestError(
            400,
            "This model's maximum context length is 8192 tokens. Please reduce the length of the messages.",
          ),
        ),
        doneRound("recovered"),
      ],
    },
    {
      name: "fallback.reset-escalation",
      host: hostConfig({
        fallbackChain: [{ id: "backup", model: "m2", baseUrl: "http://127.0.0.1" }],
      }),
      script: [
        failure(requestError(503, "down")),
        failure(
          requestError(
            400,
            "This model's maximum context length is 8192 tokens. Please reduce the length of the messages.",
          ),
        ),
        doneRound("recovered"),
      ],
    },
    {
      name: "fallback.chain-exhausted",
      host: hostConfig({
        fallbackChain: [
          { id: "backup1", model: "m2", baseUrl: "http://127.0.0.1" },
          { id: "backup2", model: "m3", baseUrl: "http://127.0.0.1" },
        ],
      }),
      script: [
        failure(requestError(503, "first")),
        failure(requestError(503, "second")),
        failure(requestError(503, "third")),
      ],
    },
    /* 线上细节 */
    {
      name: "wire.abort-signal-present",
      host: hostConfig({ abortSignal: true }),
      script: [doneRound()],
    },
    {
      name: "wire.tool-progress-throttle",
      host: hostConfig(),
      script: [
        round(assistant("done"), {
          emits: [
            progress(1, ["read_file"], "a.txt", 10),
            progress(1, ["read_file"], "a.txt", 20),
            progress(1, ["read_file"], "a.txt", 600),
          ],
        }),
      ],
    },
    {
      name: "wire.tool-progress-changed-key",
      host: hostConfig(),
      script: [
        round(assistant("done"), {
          emits: [progress(1, ["read_file"], "a.txt", 10), progress(2, ["read_file", "grep"], "a.txt", 20)],
        }),
      ],
    },
    {
      name: "wire.round-start-each-round",
      host: hostConfig({ incremental: true }),
      script: [
        round(assistant("", [toolCall("r1", "read_file")]), { responseId: "resp-1" }),
        round(assistant("done"), { responseId: "resp-2" }),
      ],
    },
    {
      name: "wire.usage-anchor-two-clamps",
      host: hostConfig({
        provider: { ...PROVIDER, contextWindow: 100_000 },
        usageAnchor: { inputTokens: 5000, messageCount: 1 },
      }),
      script: [doneRound()],
    },
    {
      name: "wire.usage-anchor-tail",
      host: hostConfig({
        provider: { ...PROVIDER, contextWindow: 100_000 },
        usageAnchor: { inputTokens: 5000, messageCount: 0 },
      }),
      script: [readRound("r1", "read_file"), doneRound()],
    },
  ];
}

/* ────────────────────────── 主流程 ────────────────────────── */

async function main() {
  const mode = process.argv[2] ?? "record";
  const module = await loadAgentLoop();
  const runAgentLoop = module.runAgentLoop;
  if (typeof runAgentLoop !== "function") {
    throw new Error("agent-loop.ts 没有导出 runAgentLoop");
  }
  const providerErrors = await import(
    pathToFileURL(path.join(repoRoot, "src", "agent", "provider-error.ts")).href
  );
  errorClasses.ProviderRequestError = providerErrors.ProviderRequestError;
  errorClasses.ProviderTimeoutError = providerErrors.ProviderTimeoutError;

  const cases = buildCases();
  if (cases.length < MIN_CASES) {
    throw new Error(`用例矩阵只有 ${cases.length} 条，少于最小覆盖量 ${MIN_CASES}`);
  }
  const names = new Set();
  for (const testCase of cases) {
    if (names.has(testCase.name)) throw new Error(`用例名重复：${testCase.name}`);
    names.add(testCase.name);
  }

  const results = [];
  for (const testCase of cases) {
    results.push(await runCase(testCase, runAgentLoop));
  }

  if (mode === "record") {
    await mkdir(fixturesDir, { recursive: true });
    await writeFile(
      casesPath,
      `${JSON.stringify({ generatedBy: "scripts/rust-agent-loop-contract.mjs", count: cases.length, cases }, null, 2)}\n`,
      "utf8",
    );
    await writeFile(
      expectedPath,
      `${JSON.stringify(
        {
          generatedBy: "scripts/rust-agent-loop-contract.mjs",
          node: process.version,
          count: results.length,
          results,
        },
        null,
        2,
      )}\n`,
      "utf8",
    );
    console.log(`recorded ${results.length} cases → ${path.relative(repoRoot, fixturesDir)}`);
    return;
  }
  if (mode !== "check") throw new Error(`未知模式：${mode}（record / check）`);

  const expected = JSON.parse(await readFile(expectedPath, "utf8"));
  const byName = new Map(expected.results.map((item) => [item.name, item]));
  let failures = 0;
  for (const result of results) {
    const recorded = byName.get(result.name);
    if (!recorded) {
      failures += 1;
      console.error(`缺录制：${result.name}`);
      continue;
    }
    for (const field of ["events", "summary", "outcome"]) {
      if (recorded[field] !== result[field]) {
        failures += 1;
        console.error(`不一致：${result.name}.${field}`);
        console.error(`  录制：${recorded[field]}`);
        console.error(`  现在：${result[field]}`);
      }
    }
  }
  if (failures > 0) {
    throw new Error(`${failures} 处与录制不一致（Node 侧语义变了就重新 record）`);
  }
  console.log(`check ok：${results.length} 条用例与录制一致`);
}

await main();