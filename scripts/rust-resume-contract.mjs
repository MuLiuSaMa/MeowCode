#!/usr/bin/env node
/**
 * 中断 / 恢复契约（`meowcode-rs/fixtures/resume/`）。
 *
 *   node scripts/rust-resume-contract.mjs record   逐个场景录制 fixture
 *   node scripts/rust-resume-contract.mjs check    重录到临时目录并与已提交的 fixture 逐字节比对
 *
 * 钉住的东西（对应 `src/agent/session-recovery.ts` 的 `recoverSession`，以及
 * `src/agent/runtime.ts` 的 `finalizePartial` / `runPrompt` 收尾）：
 * - `before`：进程「被杀」那一刻会话文件里的**原始字节**；
 * - `after`：真实 `recoverSession` 跑完后的原始字节（补齐 user / 审批拒绝 / tool 配对 /
 *   半截回答 / `turn_end(interrupted)` / 压缩收尾 / `recovery` 记录，顺序全在里面）；
 * - `recovery` / `recoveryJson`：恢复后的内存状态（`RecoveryResult`）与 `JSON.stringify`；
 * - `partialBefore`：恢复前 `.partial/<会话 id>.json` 的原文（没有则 null）；
 * - `recoveryIds` / `recoveryDates`：恢复阶段按真实顺序消耗的 uuid 与时间戳——Rust 侧回放它；
 * - `tree`：恢复后 `sessions/` 的目录树（`.partial/` 目录留下、文件被清掉）。
 *
 * 场景：
 * - `stream-interrupt`：真实 `AgentRuntime` 跑一遍，模型流吐了 2100 字后断开 →
 *   `finalizePartial` 把半截回答补成 assistant 消息、清 partial、写 `turn_end(error)`；
 *   再恢复一次应当什么都不写（回合已闭合）；
 * - `tool-killed`：工具执行中被杀 → 开着的回合、已执行工具的结果在，未执行的调用缺结果；
 * - `resume-open`：完整恢复面（队列回落补 user、未决审批、tool 配对、半截回答、两个未完成
 *   压缩、两个开着的回合、设置合并、用量锚点因压缩而为 null）；
 * - `resume-complete`：正常结束的会话 → 恢复不改任何字节；
 * - `dangling-user`：user 消息之后、turn_start 之前被杀 → `recovered-<uuid8>` 补 turn_end；
 * - `partial-already-persisted`：`finalizePartial` 写完消息、删 partial 前被杀 → 不重复补消息。
 *
 * 确定性：`crypto.randomUUID` 换成计数器、`globalThis.Date` 换成脚本化时钟（与
 * `scripts/rust-partial-contract.mjs` 同一套做法）；模型流由 `fetch` 桩回放。
 */
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import { promises as fsp } from "node:fs";
import { mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const defaultFixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "resume");
const fixturesDir = process.env.MEOW_RESUME_FIXTURES ?? defaultFixturesDir;
const nodeFixturesDir = path.join(fixturesDir, "node");
const ROOT_PLACEHOLDER = "<root>";

const PROVIDER = {
  id: "p",
  name: "P",
  protocol: "openai-chat-completions",
  baseUrl: "http://localhost/v1",
  apiKey: "contract-key",
  model: "m",
  contextWindow: 128000,
  maxTokens: 4096,
};

const LONG = "A".repeat(2100);

function text(id, name, args) {
  return {
    id,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
}

// ───────────────────────────── 场景 ─────────────────────────────

/**
 * 工具执行中被杀：assistant 声明了两个调用，call-1 已有结果，call-2 还在跑时进程没了。
 * 写入顺序与 runtime 一致：assistant 落盘 → usage → tool_call_started → tool 结果。
 */
async function buildToolKilled(session) {
  await session.appendSessionSettings({ approvalMode: "auto" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "edit things",
    providerId: "p",
    model: "m",
    approvalMode: "auto",
  });
  await session.appendMessage({ role: "user", content: "edit things" });
  await session.appendMessage({
    role: "assistant",
    content: null,
    tool_calls: [
      text("call-1", "write_file", { path: "a.txt", content: "x" }),
      text("call-2", "read_file", { path: "b.txt" }),
    ],
  });
  await session.appendUsage({
    inputTokens: 321,
    outputTokens: 42,
    source: "chat",
    turnId: "t1",
  });
  await session.appendToolCallStarted({
    turnId: "t1",
    callId: "call-1",
    tool: "write_file",
    input: { path: "a.txt", content: "x" },
  });
  await session.appendMessage({
    role: "tool",
    content: "wrote a.txt",
    tool_call_id: "call-1",
    name: "write_file",
  });
  await session.appendToolCallStarted({
    turnId: "t1",
    callId: "call-2",
    tool: "read_file",
    input: { path: "b.txt" },
  });
}

/**
 * 恢复面的全集：两个开着的回合。
 * t1 在 turn_start 之后就崩了（只有 queueId，user 文本要从 queued_prompt 回落）；
 * t2 走到工具审批 + 半个回答。
 */
async function buildResumeOpen(session) {
  await session.appendSessionSettings({ approvalMode: "read-only" });
  await session.appendSessionSettings({
    mode: "goal",
    agentProfile: "complex",
    harnessArchitecture: "custom-arch",
  });
  await session.appendQueuedPrompt("q1", "queued hello");
  await session.appendTurnStart({ turnId: "t0", text: "earlier" });
  await session.appendMessage({ role: "user", content: "earlier" });
  await session.appendMessage({ role: "assistant", content: "first answer" });
  // 旧版本/裁剪留下的孤儿 tool 结果：恢复不动它，但用量锚点的 repairToolPairs 会把它丢掉。
  await session.appendMessage({ role: "tool", content: "orphan result", tool_call_id: "gone" });
  await session.appendUsage({ inputTokens: 500, outputTokens: 10, source: "chat", turnId: "t0" });
  await session.appendTurnEnd({ turnId: "t0", status: "completed" });
  await session.appendTurnStart({ turnId: "t1", queueId: "q1" });
  await session.appendTurnStart({ turnId: "t2", text: "second" });
  await session.appendMessage({
    role: "assistant",
    content: null,
    tool_calls: [
      text("call-a", "read_file", { path: "a.txt" }),
      text("call-b", "write_file", { path: "a.txt", content: "x" }),
      text("call-c", "write_file", { path: "a.txt", content: "y" }),
    ],
  });
  await session.appendToolCallStarted({
    turnId: "t2",
    callId: "call-a",
    tool: "read_file",
    input: { path: "a.txt" },
  });
  // b 还挂在审批上（进程死时没结论），c 已经批过并执行完：恢复只应当拒绝 b
  await session.appendApprovalRequested({
    turnId: "t2",
    callId: "call-b",
    tool: "write_file",
    input: { path: "a.txt", content: "x" },
  });
  await session.appendApprovalRequested({
    turnId: "t2",
    callId: "call-c",
    tool: "write_file",
    input: { path: "a.txt", content: "y" },
  });
  await session.appendApproval("call-c", "write_file", { path: "a.txt", content: "y" }, true, {
    turnId: "t2",
  });
  await session.appendMessage({
    role: "tool",
    content: "file body",
    tool_call_id: "call-a",
    name: "read_file",
  });
  await session.appendMessage({
    role: "tool",
    content: "wrote a.txt",
    tool_call_id: "call-c",
    name: "write_file",
  });
  await session.writePartial({
    turnId: "t2",
    round: 3,
    content: "half an answer",
    reasoning: "think",
  });
  await session.appendCompactionStarted({ compactionId: "c1", turnId: "t2", reason: "overflow" });
  await session.appendCompactionSummary("summarized already");
  await session.appendCompactionStarted({ compactionId: "c2", reason: "manual" });
}

/**
 * 用量锚点的读侧投影：老会话里留着中止回合的孤儿 tool 结果与空 assistant，
 * `repairToolPairs` 会把它们丢掉，锚点只数留下来的有效消息。
 */
async function buildResumeUsageAnchor(session) {
  await session.appendSessionSettings({ approvalMode: "full", mode: "plan" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "legacy",
    providerId: "p",
    model: "m",
    approvalMode: "full",
  });
  await session.appendMessage({ role: "user", content: "legacy" });
  await session.appendMessage({
    role: "assistant",
    content: null,
    tool_calls: [text("call-x", "read_file", { path: "a.txt" })],
  });
  await session.appendMessage({
    role: "tool",
    content: "ok",
    tool_call_id: "call-x",
    name: "read_file",
  });
  // 中止回合留下的空 assistant（没有结果、没有正文）与孤儿 tool 结果
  await session.appendMessage({
    role: "assistant",
    content: null,
    tool_calls: [text("call-y", "read_file", { path: "b.txt" })],
  });
  await session.appendMessage({ role: "tool", content: "orphan", tool_call_id: "gone" });
  await session.appendContextNote("inline note", "plugin");
  await session.appendUsage({
    inputTokens: 777,
    outputTokens: 3,
    source: "chat",
    turnId: "t1",
  });
  await session.appendTurnEnd({ turnId: "t1", status: "completed" });
}

/** 正常结束的会话：恢复必须一个字节都不改。 */
async function buildResumeComplete(session) {
  await session.appendSessionSettings({ approvalMode: "ask", mode: "plan", agentProfile: "minimal" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "hi",
    providerId: "p",
    model: "m",
    approvalMode: "ask",
  });
  await session.appendMessage({ role: "user", content: "hi" });
  await session.appendMessage({ role: "assistant", content: "hello" });
  await session.appendUsage({
    inputTokens: 1234,
    outputTokens: 5,
    source: "chat",
    turnId: "t1",
  });
  // 保活刷新不是主对话样本：`lastChatUsage` 要跳过它
  await session.appendUsage({ inputTokens: 9999, outputTokens: 1, source: "keepalive" });
  await session.appendMetrics({ responseMs: 10, turnId: "t1", status: "completed" });
  await session.appendTurnEnd({ turnId: "t1", status: "completed" });
}

/** user 消息之后、turn_start 之前被杀（旧写入顺序）。 */
async function buildDanglingUser(session) {
  await session.appendSessionSettings({ approvalMode: "default" });
  await session.appendMessage({ role: "user", content: "sent before crash" });
}

/** finalizePartial 写完 assistant、删 partial 之前被杀：恢复不能重复补同一条消息。 */
async function buildPartialAlreadyPersisted(session) {
  await session.appendTurnStart({ turnId: "t1", text: "go" });
  await session.appendMessage({ role: "user", content: "go" });
  await session.appendMessage({
    role: "assistant",
    content: "half an answer",
    reasoning: "think",
  });
  await session.writePartial({
    turnId: "t1",
    round: 1,
    content: "half an answer",
    reasoning: "think",
  });
}

const scenarios = [
  {
    name: "stream-interrupt",
    kind: "runtime",
    prompt: "write a long answer",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    expect: {
      actions: [],
      recovered: false,
      interrupted: false,
      lastError: "stream exploded",
    },
  },
  {
    name: "tool-killed",
    kind: "store",
    build: buildToolKilled,
    expect: {
      actions: ["repaired 1 tool call(s)", "closed interrupted turn"],
      recovered: true,
      interrupted: true,
      lastError: null,
      lastUsageInputTokens: 321,
      lastUsageAnchor: { inputTokens: 321, messageCount: 2 },
    },
  },
  {
    name: "resume-open",
    kind: "store",
    build: buildResumeOpen,
    expect: {
      actions: [
        "restored user message",
        "closed interrupted turn",
        "denied pending approval for write_file",
        "repaired 1 tool call(s)",
        "recovered partial assistant response",
        "closed interrupted turn",
        "closed compaction with summary",
        "marked interrupted compaction",
      ],
      recovered: true,
      interrupted: true,
      lastError: null,
    },
  },
  {
    name: "resume-usage-anchor",
    kind: "store",
    build: buildResumeUsageAnchor,
    expect: {
      actions: [],
      recovered: false,
      interrupted: false,
      lastError: null,
      lastUsageInputTokens: 777,
      lastUsageAnchor: { inputTokens: 777, messageCount: 4 },
    },
  },
  {
    name: "resume-complete",
    kind: "store",
    build: buildResumeComplete,
    expect: {
      actions: [],
      recovered: false,
      interrupted: false,
      lastError: null,
      lastUsageInputTokens: 1234,
      lastUsageAnchor: { inputTokens: 1234, messageCount: 2 },
    },
  },
  {
    name: "dangling-user",
    kind: "store",
    build: buildDanglingUser,
    expect: {
      actions: ["closed dangling user message"],
      recovered: true,
      interrupted: true,
      lastError: null,
    },
  },
  {
    name: "partial-already-persisted",
    kind: "store",
    build: buildPartialAlreadyPersisted,
    expect: {
      actions: ["closed interrupted turn"],
      recovered: true,
      interrupted: true,
      lastError: null,
    },
  },
];

// ───────────────────────────── 真实 runtime（流中断）─────────────────────────────

async function runStreamInterrupt(root, sessionsDir, workspace, scenario) {
  const encoder = new TextEncoder();
  const chunks = [
    `data: ${JSON.stringify({ choices: [{ delta: { role: "assistant", content: LONG } }] })}\n\n`,
  ];
  globalThis.fetch = async () => {
    let sent = 0;
    const stream = new ReadableStream({
      pull(controller) {
        if (sent < chunks.length) {
          controller.enqueue(encoder.encode(chunks[sent]));
          sent += 1;
          return;
        }
        // 帧读完才断流：消费者已经收到的半截文本必须留在 partial 里
        controller.error(new Error("stream exploded"));
      },
    });
    return new Response(stream, {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  };

  const { AgentRuntime } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "runtime.js")).href
  );
  const runtime = new AgentRuntime({
    providers: [PROVIDER],
    sessionsDir,
    homeDir: root,
    workspace,
    systemPrompt: scenario.systemPrompt,
    systemSegments: [],
    injectInstructions: false,
    memory: false,
    distill: false,
    learning: false,
    snapshots: { enabled: false },
    enableTaskTool: false,
    allowedTools: scenario.tools,
  });
  await runtime.newSession(workspace);
  // 先落标题：跳过首条消息触发的后台标题请求（它会额外消耗一次模型调用与一条事件）
  await runtime.current.appendTitle("Interrupted turn");
  await runtime.prompt(scenario.prompt);
  await new Promise((resolve) => setTimeout(resolve, 50));
  const file = runtime.current.filePath;
  await runtime.close?.().catch(() => undefined);
  return file;
}

// ───────────────────────────── record-one ─────────────────────────────

async function exists(file) {
  try {
    await fsp.access(file);
    return true;
  } catch {
    return false;
  }
}

async function recordOne(name) {
  const scenario = scenarios.find((entry) => entry.name === name);
  if (!scenario) throw new Error(`未知用例：${name}`);

  // ---- 确定性 id / 时钟（必须在 import runtime / session-store 之前打好补丁）----
  const RealDate = Date;
  const uuidLog = [];
  let uuidCounter = 0;
  crypto.randomUUID = () => {
    const value = `${String(uuidCounter++).padStart(8, "0")}-0000-4000-8000-000000000000`;
    uuidLog.push(value);
    return value;
  };
  syncBuiltinESMExports();

  const BASE_MS = RealDate.parse("2026-01-01T00:00:00.000Z");
  const dateLog = [];
  let clockIndex = 0;
  class ScriptedDate extends RealDate {
    constructor(...args) {
      if (args.length === 0) {
        const ms = BASE_MS + clockIndex++ * 1000;
        dateLog.push(new RealDate(ms).toISOString());
        super(ms);
      } else {
        super(...args);
      }
    }

    static now() {
      return BASE_MS + clockIndex * 1000;
    }
  }
  globalThis.Date = ScriptedDate;

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-resume-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  const file = path.join(sessionsDir, "session.jsonl");

  const { SessionStore } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "session-store.js")).href
  );
  const { recoverSession } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "session-recovery.js")).href
  );

  let sessionFile = file;
  let store = null;
  if (scenario.kind === "runtime") {
    sessionFile = await runStreamInterrupt(root, sessionsDir, workspace, scenario);
  } else {
    store = await SessionStore.create(file, root);
    await scenario.build(store);
    await store.flush();
  }

  // JSON 里的 Windows 路径是双反斜杠，先替换转义形式再替换原始形式
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (value) =>
    String(value)
      .split(escapedRoot)
      .join(ROOT_PLACEHOLDER)
      .split(root)
      .join(ROOT_PLACEHOLDER)
      .split(String(process.pid))
      .join("<pid>");

  const sessionId = (await SessionStore.load(sessionFile)).id;
  const partialPath = path.join(path.dirname(sessionFile), ".partial", `${sessionId}.json`);
  const partialBefore = (await exists(partialPath)) ? await fsp.readFile(partialPath, "utf8") : null;
  const before = substitute(await fsp.readFile(sessionFile, "utf8"));

  // ---- 进程重启：关掉旧句柄，从磁盘重新加载，再跑真实 recoverSession ----
  if (store) await store.close();
  const markIds = uuidLog.length;
  const markDates = dateLog.length;
  const reopened = await SessionStore.load(sessionFile);
  const result = await recoverSession(reopened);
  // 先切 id / 时间戳，再 close()：close 会顺手刷 `index.json`，那是索引写者的事，
  // 不在这份契约里（它用的是自己的临时文件名与时间戳）。
  const recoveryIds = uuidLog.slice(markIds);
  const recoveryDates = dateLog.slice(markDates);
  await reopened.close();

  const after = substitute(await fsp.readFile(sessionFile, "utf8"));
  const partialAfter = (await exists(partialPath)) ? await fsp.readFile(partialPath, "utf8") : null;

  // ---- 录制期自检：场景的语义必须真的发生（防止脚本悄悄漂移）----
  const assert = (condition, message) => {
    if (!condition) throw new Error(`用例 ${name}：${message}`);
  };
  assert(
    JSON.stringify(result.actions) === JSON.stringify(scenario.expect.actions),
    `actions 不符：${JSON.stringify(result.actions)}`,
  );
  assert(result.recovered === scenario.expect.recovered, `recovered 不符：${result.recovered}`);
  assert(
    result.interrupted === scenario.expect.interrupted,
    `interrupted 不符：${result.interrupted}`,
  );
  assert(result.lastError === scenario.expect.lastError, `lastError 不符：${result.lastError}`);
  if ("lastUsageInputTokens" in scenario.expect) {
    assert(
      result.lastUsageInputTokens === scenario.expect.lastUsageInputTokens,
      `lastUsageInputTokens 不符：${result.lastUsageInputTokens}`,
    );
  }
  if ("lastUsageAnchor" in scenario.expect) {
    assert(
      JSON.stringify(result.lastUsageAnchor) === JSON.stringify(scenario.expect.lastUsageAnchor),
      `lastUsageAnchor 不符：${JSON.stringify(result.lastUsageAnchor)}`,
    );
  }
  assert(partialAfter === null, "恢复后 partial 还在");

  // 幂等：再恢复一次不写任何东西
  const reopenedAgain = await SessionStore.load(sessionFile);
  const second = await recoverSession(reopenedAgain);
  const afterSecond = substitute(await fsp.readFile(sessionFile, "utf8"));
  await reopenedAgain.close();
  assert(!second.recovered && second.actions.length === 0, "第二次恢复又写了东西");
  assert(afterSecond === after, "第二次恢复改动了文件");

  // 目录树：`.partial/` 目录留下、文件被清掉。`index.json` 是索引写者的产物，跳过；
  // 会话文件名带时间戳 slug / 临时目录后缀，用占位符（Rust 侧用固定名）。
  const tree = { dirs: [], files: [] };
  for (const entry of await readdir(sessionsDir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      tree.dirs.push(entry.name);
      for (const nested of await readdir(path.join(sessionsDir, entry.name), { withFileTypes: true })) {
        const nestedPath = `${entry.name}/${nested.name}`;
        if (nested.isDirectory()) tree.dirs.push(nestedPath);
        else if (entry.name === ".partial") tree.files.push(`${entry.name}/<sessionId>.json`);
        else tree.files.push(nestedPath);
      }
    } else if (entry.name !== "index.json") {
      tree.files.push("<sessionFile>");
    }
  }
  tree.dirs.sort();
  tree.files.sort();

  const fixture = {
    name: scenario.name,
    sessionId,
    before,
    after,
    partialBefore,
    partialAfter,
    recovery: result,
    recoveryJson: JSON.stringify(result),
    recoveryIds,
    recoveryDates,
    tree,
  };
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    path.join(nodeFixturesDir, `${scenario.name}.json`),
    JSON.stringify(fixture, null, 2) + "\n",
  );
  await rm(root, { recursive: true, force: true });
  process.exit(0);
}

// ───────────────────────────── 入口 ─────────────────────────────

const [command, argument] = process.argv.slice(2);

if (command === "record-one") {
  await recordOne(argument);
} else if (command === "record") {
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    JSON.stringify(
      {
        provider: PROVIDER,
        cases: scenarios.map((scenario) => ({
          name: scenario.name,
          kind: scenario.kind,
          ...(scenario.prompt ? { prompt: scenario.prompt } : {}),
          ...(scenario.systemPrompt ? { systemPrompt: scenario.systemPrompt } : {}),
          ...(scenario.tools ? { tools: scenario.tools } : {}),
          expect: scenario.expect,
        })),
      },
      null,
      2,
    ) + "\n",
  );
  for (const scenario of scenarios) {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", scenario.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${scenario.name} 录制失败`);
    process.stdout.write(`recorded ${scenario.name}\n`);
  }
} else if (command === "check") {
  const scratch = await mkdtemp(path.join(os.tmpdir(), "meow-resume-check-"));
  let mismatched = 0;
  for (const scenario of scenarios) {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", scenario.name],
      {
        stdio: "inherit",
        cwd: repoRoot,
        env: { ...process.env, MEOW_RESUME_FIXTURES: scratch },
      },
    );
    if (result.status !== 0) throw new Error(`用例 ${scenario.name} 重录失败`);
    const expected = await fsp.readFile(path.join(nodeFixturesDir, `${scenario.name}.json`), "utf8");
    const actual = await fsp.readFile(path.join(scratch, "node", `${scenario.name}.json`), "utf8");
    if (expected !== actual) {
      mismatched += 1;
      process.stdout.write(`mismatch ${scenario.name}\n`);
    } else {
      process.stdout.write(`ok ${scenario.name}\n`);
    }
  }
  await rm(scratch, { recursive: true, force: true });
  if (mismatched) throw new Error(`${mismatched} 个用例与 fixture 不一致`);
  process.stdout.write("all resume fixtures match\n");
} else {
  process.stderr.write("usage: node scripts/rust-resume-contract.mjs record|check\n");
  process.exit(1);
}
