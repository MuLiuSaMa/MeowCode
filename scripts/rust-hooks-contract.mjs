#!/usr/bin/env node
/**
 * 插件 hook 合并语义的契约 fixtures（`meowcode-rs/fixtures/hooks/`）。
 *
 *   node scripts/rust-hooks-contract.mjs write    生成用例表 `cases.json`
 *   node scripts/rust-hooks-contract.mjs record   用 Node 的 `runHook` 逐条跑，把结果、
 *                                                 被改写后的 event、每个 handler 的入参快照
 *                                                 与上报的错误录到 `node/<name>.json`
 *   node scripts/rust-hooks-contract.mjs check    重新跑一遍并与录制比对（改了 Node 语义时用）
 *
 * 零插件依赖：`registry` 是假对象，handler 由用例表里的规格构造（返回 / 抛错 / 超时）。
 * 每个 handler 在被调用时先记一份 event 与 context 的深拷贝——transform 链「后注册的 handler
 * 看到前者改过的值」这条规则只能靠快照钉住。
 */
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "hooks");
const nodeDir = path.join(fixturesDir, "node");

// ---------------------------------------------------------------------------
// 事件原型：每个 hook 一份最小但字段齐全的 event
// ---------------------------------------------------------------------------
const EVENTS = {
  tool_call: { name: "read_file", callId: "c1", input: { path: "a.ts" } },
  tool_result: { name: "read_file", callId: "c1", output: "old", ok: true },
  prompt_submit: { text: "hello" },
  permission_request: { toolName: "run_command", input: { command: "ls" } },
  context_inject: { prompt: "p" },
  before_provider_request: {
    messages: [{ role: "user", content: "hi" }],
    tools: [{ type: "function", function: { name: "read_file" } }],
  },
  turn_start: { sessionId: "s1" },
  turn_stop: { reason: "end_turn" },
  turn_end: { sessionId: "s1" },
  session_start: { sessionId: "s1" },
  session_end: { sessionId: "s1" },
  session_info_changed: { sessionId: "s1" },
  model_switch: { provider: "p", model: "m" },
  subagent_start: { subagentId: "a1" },
  subagent_stop: { subagentId: "a1" },
  compaction_start: { reason: "auto" },
  compaction_end: { reason: "auto" },
  interrupt: { reason: "user" },
  tool_execution_start: { callId: "c1" },
  tool_execution_end: { callId: "c1" },
  assistant_message_start: { turnId: "t1" },
  assistant_message_end: { turnId: "t1" },
};

const HOOK_NAMES = Object.keys(EVENTS);
const CONTEXT = { permissionMode: "ask", chatMode: "chat" };

const ret = (pluginId, value) => ({ pluginId, kind: "return", value });
const thr = (pluginId, message) => ({ pluginId, kind: "throw", message });
const hang = (pluginId) => ({ pluginId, kind: "timeout" });

/** 用例表：{ name, hook, handlers, context?, timeoutMs?, envTimeout? }。 */
function buildCases() {
  const cases = [];
  const add = (name, hook, handlers, extra = {}) =>
    cases.push({
      name,
      hook,
      event: EVENTS[hook],
      context: extra.context === undefined ? CONTEXT : extra.context,
      handlers,
      ...(extra.timeoutMs === undefined ? {} : { timeoutMs: extra.timeoutMs }),
      ...(extra.envTimeout === undefined ? {} : { envTimeout: extra.envTimeout }),
    });

  // ---- 基础：无 handler / 非对象结果 ----
  for (const hook of ["tool_call", "tool_result", "prompt_submit", "permission_request"]) {
    add(`${hook}.no-handlers`, hook, []);
  }
  add("tool_call.non-object-null", "tool_call", [ret("p1", null)]);
  add("tool_call.non-object-number", "tool_call", [ret("p1", 5)]);
  add("tool_call.non-object-string", "tool_call", [ret("p1", "x")]);
  add("tool_call.non-object-false", "tool_call", [ret("p1", false)]);
  add("tool_call.array-result", "tool_call", [ret("p1", [1, 2])]);
  add("tool_call.array-result-then-transform", "tool_call", [
    ret("p1", [1, 2]),
    ret("p2", { input: { path: "b.ts" } }),
  ]);

  // ---- transform 链 ----
  add("tool_call.transform-single", "tool_call", [ret("p1", { input: { path: "b.ts" } })]);
  add("tool_call.transform-chain", "tool_call", [
    ret("p1", { input: { path: "b.ts" } }),
    ret("p2", { input: { path: "c.ts" } }),
  ]);
  add("tool_call.transform-input-not-object", "tool_call", [ret("p1", { input: "b.ts" })]);
  add("tool_call.transform-input-array", "tool_call", [ret("p1", { input: ["b.ts"] })]);
  add("tool_call.transform-input-missing", "tool_call", [ret("p1", { other: 1 })]);
  add("tool_result.transform-both", "tool_result", [ret("p1", { output: "new", ok: false })]);
  add("tool_result.transform-output-only", "tool_result", [ret("p1", { output: "new" })]);
  add("tool_result.transform-ok-only", "tool_result", [ret("p1", { ok: false })]);
  add("tool_result.transform-wrong-types", "tool_result", [
    ret("p1", { output: 5, ok: "no" }),
  ]);
  add("tool_result.transform-chain", "tool_result", [
    ret("p1", { output: "one" }),
    ret("p2", { output: "two", ok: false }),
  ]);
  add("prompt_submit.transform", "prompt_submit", [ret("p1", { text: "changed" })]);
  add("prompt_submit.transform-wrong-type", "prompt_submit", [ret("p1", { text: 42 })]);
  add("prompt_submit.transform-chain", "prompt_submit", [
    ret("p1", { text: "one" }),
    ret("p2", { text: "two" }),
  ]);

  // ---- block 短路 ----
  add("tool_call.block", "tool_call", [ret("p1", { block: true })]);
  add("tool_call.block-with-reason", "tool_call", [ret("p1", { block: true, reason: "nope" })]);
  add("tool_call.block-reason-not-string", "tool_call", [ret("p1", { block: true, reason: 5 })]);
  add("tool_call.block-after-transform", "tool_call", [
    ret("p1", { input: { path: "b.ts" } }),
    ret("p2", { block: true, reason: "stop" }),
  ]);
  add("tool_call.block-not-true", "tool_call", [ret("p1", { block: "yes" })]);
  add("permission_request.block", "permission_request", [ret("p1", { block: true })]);
  add("permission_request.block-with-reason", "permission_request", [
    ret("p1", { block: true, reason: "denied by policy" }),
  ]);
  add("turn_stop.block", "turn_stop", [ret("p1", { block: true, reason: "keep going" })]);
  add("turn_start.block", "turn_start", [ret("p1", { block: true })]);

  // ---- permission 折叠 ----
  add("tool_call.permission-deny", "tool_call", [ret("p1", { permission: "deny" })]);
  add("tool_call.permission-deny-reason", "tool_call", [
    ret("p1", { permission: "deny", reason: "no" }),
  ]);
  add("tool_call.permission-deny-reason-not-string", "tool_call", [
    ret("p1", { permission: "deny", reason: 7 }),
  ]);
  add("permission_request.permission-deny", "permission_request", [
    ret("p1", { permission: "deny" }),
  ]);
  add("permission_request.permission-deny-reason", "permission_request", [
    ret("p1", { permission: "deny", reason: "policy" }),
  ]);
  add("tool_call.permission-ask", "tool_call", [ret("p1", { permission: "ask" })]);
  add("tool_call.permission-ask-reason", "tool_call", [
    ret("p1", { permission: "ask", reason: "needs review" }),
  ]);
  add("tool_call.permission-allow", "tool_call", [ret("p1", { permission: "allow" })]);
  add("tool_call.permission-allow-then-ask", "tool_call", [
    ret("p1", { permission: "allow" }),
    ret("p2", { permission: "ask", reason: "second" }),
  ]);
  add("tool_call.permission-ask-then-allow", "tool_call", [
    ret("p1", { permission: "ask", reason: "first" }),
    ret("p2", { permission: "allow" }),
  ]);
  add("tool_call.permission-ask-twice", "tool_call", [
    ret("p1", { permission: "ask", reason: "first" }),
    ret("p2", { permission: "ask", reason: "second" }),
  ]);
  add("tool_call.permission-allow-twice", "tool_call", [
    ret("p1", { permission: "allow" }),
    ret("p2", { permission: "allow" }),
  ]);
  add("tool_call.permission-ask-reason-then-ask-no-reason", "tool_call", [
    ret("p1", { permission: "ask", reason: "first" }),
    ret("p2", { permission: "ask" }),
  ]);
  add("tool_call.permission-ask-no-reason-then-ask-reason", "tool_call", [
    ret("p1", { permission: "ask" }),
    ret("p2", { permission: "ask", reason: "second" }),
  ]);
  add("tool_call.permission-unknown-value", "tool_call", [ret("p1", { permission: "maybe" })]);
  add("tool_call.permission-plus-transform", "tool_call", [
    ret("p1", { permission: "ask", reason: "review", input: { path: "b.ts" } }),
  ]);
  add("permission_request.permission-allow-then-ask", "permission_request", [
    ret("p1", { permission: "allow" }),
    ret("p2", { permission: "ask", reason: "confirm" }),
  ]);
  add("permission_request.permission-ask-then-deny", "permission_request", [
    ret("p1", { permission: "ask", reason: "confirm" }),
    ret("p2", { permission: "deny", reason: "final" }),
  ]);
  add("tool_result.permission-ignored", "tool_result", [ret("p1", { permission: "ask" })]);

  // ---- 失败降级 ----
  add("tool_call.throw-then-transform", "tool_call", [
    thr("p1", "boom"),
    ret("p2", { input: { path: "b.ts" } }),
  ]);
  add("tool_call.throw-only", "tool_call", [thr("p1", "boom")]);
  add("tool_call.throw-twice", "tool_call", [thr("p1", "first"), thr("p2", "second")]);
  add("tool_call.timeout-then-transform", "tool_call", [
    hang("p1"),
    ret("p2", { input: { path: "b.ts" } }),
  ], { timeoutMs: 5 });
  add("tool_call.timeout-only", "tool_call", [hang("p1")], { timeoutMs: 5 });
  add("tool_call.timeout-message-from-env", "tool_call", [hang("p1")], {
    envTimeout: "7",
  });
  add("tool_call.timeout-message-from-env-invalid", "tool_call", [hang("p1")], {
    envTimeout: "abc",
  });
  add("tool_call.timeout-then-block", "tool_call", [
    hang("p1"),
    ret("p2", { block: true, reason: "stop" }),
  ], { timeoutMs: 5 });
  add("tool_call.throw-then-timeout", "tool_call", [thr("p1", "boom"), hang("p2")], {
    timeoutMs: 5,
  });

  // ---- context_inject ----
  add("context_inject.notes-single", "context_inject", [ret("p1", { notes: ["a", "b"] })]);
  add("context_inject.notes-accumulate", "context_inject", [
    ret("p1", { notes: ["a"] }),
    ret("p2", { notes: ["b", "c"] }),
  ]);
  add("context_inject.notes-filter", "context_inject", [
    ret("p1", { notes: ["a", "", "   ", 5, null, { x: 1 }, "b"] }),
  ]);
  add("context_inject.notes-all-filtered", "context_inject", [ret("p1", { notes: ["", 5] })]);
  add("context_inject.notes-not-array", "context_inject", [ret("p1", { notes: "a" })]);
  add("context_inject.notes-missing", "context_inject", [ret("p1", { other: 1 })]);
  add("context_inject.notes-empty-array", "context_inject", [ret("p1", { notes: [] })]);

  // ---- before_provider_request ----
  add("before_provider_request.messages-only", "before_provider_request", [
    ret("p1", { messages: [{ role: "user", content: "changed" }] }),
  ]);
  add("before_provider_request.tools-only", "before_provider_request", [
    ret("p1", { tools: [{ type: "function", function: { name: "write_file" } }] }),
  ]);
  add("before_provider_request.messages-chain", "before_provider_request", [
    ret("p1", { messages: [{ role: "user", content: "one" }] }),
    ret("p2", { messages: [{ role: "user", content: "two" }] }),
  ]);
  add("before_provider_request.messages-not-array", "before_provider_request", [
    ret("p1", { messages: "nope", tools: 5 }),
  ]);
  add("before_provider_request.extra-body-first", "before_provider_request", [
    ret("p1", { extraBody: { a: 1, b: 2 } }),
  ]);
  add("before_provider_request.extra-body-merge", "before_provider_request", [
    ret("p1", { extraBody: { a: 1, b: 2 } }),
    ret("p2", { extraBody: { b: 3, c: 4 } }),
  ]);
  add("before_provider_request.extra-body-not-object", "before_provider_request", [
    ret("p1", { extraBody: "x" }),
  ]);
  add("before_provider_request.extra-body-array", "before_provider_request", [
    ret("p1", { extraBody: [1] }),
  ]);
  add("before_provider_request.all-fields", "before_provider_request", [
    ret("p1", {
      messages: [{ role: "user", content: "one" }],
      tools: [{ type: "function" }],
      extraBody: { a: 1 },
    }),
  ]);

  // ---- 观察类：返回对象但 merged 为空 → undefined ----
  for (const hook of [
    "turn_start",
    "turn_end",
    "session_start",
    "session_end",
    "session_info_changed",
    "model_switch",
    "subagent_start",
    "subagent_stop",
    "compaction_start",
    "compaction_end",
    "interrupt",
    "tool_execution_start",
    "tool_execution_end",
    "assistant_message_start",
    "assistant_message_end",
  ]) {
    add(`${hook}.observe`, hook, [ret("p1", { anything: 1 })]);
  }

  // ---- context 传参 ----
  add("tool_call.no-context", "tool_call", [ret("p1", { input: { path: "b.ts" } })], {
    context: null,
  });

  return cases;
}

// ---------------------------------------------------------------------------
// 录制
// ---------------------------------------------------------------------------
async function runCase(runHook, testCase) {
  const calls = [];
  const errors = [];
  const handlers = testCase.handlers.map((spec) => ({
    // `runHook` 解构的是 `{ pluginId, handler }`（`registry.getHookHandlers` 的元素形状）
    pluginId: spec.pluginId,
    handler: (event, context) => {
      calls.push({
        pluginId: spec.pluginId,
        event: structuredClone(event),
        context: context === undefined ? null : structuredClone(context),
      });
      if (spec.kind === "throw") throw new Error(spec.message);
      if (spec.kind === "timeout") return new Promise(() => {});
      return spec.value;
    },
  }));
  const registry = {
    getHookHandlers: (name) => (name === testCase.hook ? handlers : []),
    reportHandlerError: (pluginId, hook, error) => {
      errors.push({
        pluginId,
        hook,
        message: error instanceof Error ? error.message : String(error),
      });
    },
  };
  const previous = process.env.MEOWCODE_HOOK_TIMEOUT_MS;
  if (testCase.envTimeout === undefined) delete process.env.MEOWCODE_HOOK_TIMEOUT_MS;
  else process.env.MEOWCODE_HOOK_TIMEOUT_MS = testCase.envTimeout;
  const event = structuredClone(testCase.event);
  // Node 的 `withTimeout` 给定时器调了 `unref()`：录制进程里没有别的句柄时，事件循环会直接空转退出
  // （"unsettled top-level await"），超时用例因此录不下来。这里挂一个 ref 的空定时器兜住。
  const keepAlive = setInterval(() => {}, 50);
  try {
    const result = await runHook(
      registry,
      testCase.hook,
      event,
      testCase.context === null ? undefined : testCase.context,
      testCase.timeoutMs === undefined ? undefined : { timeoutMs: testCase.timeoutMs },
    );
    return {
      resultText: result === undefined ? null : JSON.stringify(result),
      eventText: JSON.stringify(event),
      calls,
      errors,
    };
  } finally {
    clearInterval(keepAlive);
    if (previous === undefined) delete process.env.MEOWCODE_HOOK_TIMEOUT_MS;
    else process.env.MEOWCODE_HOOK_TIMEOUT_MS = previous;
  }
}

async function main() {
  const command = process.argv[2] ?? "record";
  const filter = process.argv[3];
  const { runHook } = await import(pathToFileURL(path.join(repoRoot, "dist", "plugins", "hooks.js")).href);
  const cases = buildCases();

  if (command === "write") {
    await mkdir(fixturesDir, { recursive: true });
    await writeFile(
      path.join(fixturesDir, "cases.json"),
      JSON.stringify({ hookNames: HOOK_NAMES, cases }, null, 2) + "\n",
      "utf8",
    );
    console.log(`wrote ${cases.length} hook cases to meowcode-rs/fixtures/hooks/cases.json`);
    return;
  }

  const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
  if (command === "record") {
    await mkdir(nodeDir, { recursive: true });
    for (const testCase of selected) {
      const recording = await runCase(runHook, testCase);
      await writeFile(
        path.join(nodeDir, `${testCase.name}.json`),
        JSON.stringify(recording, null, 2) + "\n",
        "utf8",
      );
    }
    console.log(`recorded ${selected.length} hook cases from Node to meowcode-rs/fixtures/hooks/node`);
    return;
  }

  if (command === "check") {
    const dir = await mkdtemp(path.join(os.tmpdir(), "meow-hooks-check-"));
    let failed = 0;
    try {
      for (const testCase of selected) {
        const recording = await runCase(runHook, testCase);
        const stored = JSON.parse(
          await readFile(path.join(nodeDir, `${testCase.name}.json`), "utf8"),
        );
        if (JSON.stringify(recording) !== JSON.stringify(stored)) {
          failed += 1;
          console.error(`${testCase.name}: recording is stale`);
        }
      }
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
    console.log(`${selected.length - failed}/${selected.length} recordings match Node`);
    if (failed) process.exitCode = 1;
    return;
  }

  throw new Error(`unknown command: ${command}`);
}

await main();
