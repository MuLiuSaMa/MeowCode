#!/usr/bin/env node
/**
 * 会话重启恢复契约（`meowcode-rs/fixtures/session-resume/`）。
 *
 *   node scripts/rust-session-resume-contract.mjs record   逐个场景录制 fixture
 *   node scripts/rust-session-resume-contract.mjs check    重录到临时目录并与已提交的 fixture 逐字节比对
 *
 * 与 `scripts/rust-resume-contract.mjs` 的区别：那份契约直接调 `recoverSession` 返回页；
 * 这份钉的是**服务端起会话的那一刻**——进程被杀后会话文件里留着半截回合，新的 actor 线程
 * 用同一个文件重新加载（`SessionStore.load` → `recoverSession`，与
 * `src/agent/runtime.ts:2628` 的 `switchSession` 同序）之后，文件必须变成什么样。
 *
 * 钉住的东西：
 * - `before`：进程「被杀」那一刻会话文件里的原始字节；
 * - `after`：重启（加载 + 真实 `recoverSession`）跑完后的原始字节；
 * - `partialBefore`：被杀前 `.partial/<会话 id>.json` 的原文（没有则 null）；
 * - `recovery` / `recoveryIds` / `recoveryDates`：恢复后的内存状态与按真实顺序消耗的
 *   uuid / 时间戳——Rust 侧用脚本化的 StoreEnv 回放，整份文件逐字节比对；
 * - `expect.actions`：录制期自检，防止脚本悄悄漂移。
 *
 * 覆盖四种中断形状：
 * - `stream-interrupted`：模型流吐了半截文本就被杀（partial 里有残文）；
 * - `tool-call-open`：assistant 声明了两个工具调用，第二个没有结果；
 * - `approval-pending`：工具还挂在审批上（进程死时没有结论）；
 * - `compaction-open`：压缩开始后没有摘要（也没有 compaction_end）。
 * 外加 `half-turn-restart`：四种形状同时出现在一个回合里，服务端测试用它跑完恢复后的新回合。
 *
 * 确定性：`crypto.randomUUID` 换成计数器、`globalThis.Date` 换成脚本化时钟（与
 * `scripts/rust-resume-contract.mjs` 同一套做法）。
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
const defaultFixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "session-resume");
const fixturesDir = process.env.MEOW_SESSION_RESUME_FIXTURES ?? defaultFixturesDir;
const nodeFixturesDir = path.join(fixturesDir, "node");
const ROOT_PLACEHOLDER = "<root>";

function text(id, name, args) {
  return {
    id,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
}

// ───────────────────────────── 场景 ─────────────────────────────

/** 模型流吐了半截文本、`finalizePartial` 还没跑就断了：只剩 `.partial/` 里的残文。 */
async function buildStreamInterrupted(session) {
  await session.appendSessionSettings({ approvalMode: "auto" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "write a long answer",
    providerId: "p",
    model: "m",
    approvalMode: "auto",
  });
  await session.appendMessage({ role: "user", content: "write a long answer" });
  await session.writePartial({
    turnId: "t1",
    round: 1,
    content: "half an answer",
    reasoning: "thinking",
  });
}

/** 工具执行中被杀：call-1 已有结果，call-2 没有。 */
async function buildToolCallOpen(session) {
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
}

/** 工具还挂在审批上：call-2 的 approval_requested 没有结论。 */
async function buildApprovalPending(session) {
  await session.appendSessionSettings({ approvalMode: "ask" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "edit things",
    providerId: "p",
    model: "m",
    approvalMode: "ask",
  });
  await session.appendMessage({ role: "user", content: "edit things" });
  await session.appendMessage({
    role: "assistant",
    content: null,
    tool_calls: [
      text("call-1", "read_file", { path: "a.txt" }),
      text("call-2", "write_file", { path: "a.txt", content: "x" }),
    ],
  });
  await session.appendToolCallStarted({
    turnId: "t1",
    callId: "call-1",
    tool: "read_file",
    input: { path: "a.txt" },
  });
  await session.appendApprovalRequested({
    turnId: "t1",
    callId: "call-2",
    tool: "write_file",
    input: { path: "a.txt", content: "x" },
  });
  await session.appendMessage({
    role: "tool",
    content: "file body",
    tool_call_id: "call-1",
    name: "read_file",
  });
}

/** 压缩开始后进程被杀：没有摘要，也没有 compaction_end。 */
async function buildCompactionOpen(session) {
  await session.appendSessionSettings({ approvalMode: "auto" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "hi",
    providerId: "p",
    model: "m",
    approvalMode: "auto",
  });
  await session.appendMessage({ role: "user", content: "hi" });
  await session.appendMessage({ role: "assistant", content: "hello" });
  await session.appendUsage({
    inputTokens: 100,
    outputTokens: 5,
    source: "chat",
    turnId: "t1",
  });
  await session.appendTurnEnd({ turnId: "t1", status: "completed" });
  await session.appendCompactionStarted({ compactionId: "c1", reason: "manual" });
}

/** 四种形状同一个回合：服务端 actor 测试的输入。 */
async function buildHalfTurnRestart(session) {
  await session.appendSessionSettings({ approvalMode: "auto" });
  await session.appendTurnStart({
    turnId: "t1",
    text: "finish the half turn",
    providerId: "p",
    model: "m",
    approvalMode: "auto",
  });
  await session.appendMessage({ role: "user", content: "finish the half turn" });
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
  await session.appendApprovalRequested({
    turnId: "t1",
    callId: "call-2",
    tool: "read_file",
    input: { path: "b.txt" },
  });
  await session.appendMessage({
    role: "tool",
    content: "wrote a.txt",
    tool_call_id: "call-1",
    name: "write_file",
  });
  await session.writePartial({
    turnId: "t1",
    round: 2,
    content: "half an answer",
    reasoning: "thinking",
  });
  await session.appendCompactionStarted({ compactionId: "c1", turnId: "t1", reason: "overflow" });
}

const scenarios = [
  {
    name: "stream-interrupted",
    build: buildStreamInterrupted,
    expect: {
      actions: ["recovered partial assistant response", "closed interrupted turn"],
      recovered: true,
      interrupted: true,
    },
  },
  {
    name: "tool-call-open",
    build: buildToolCallOpen,
    expect: {
      actions: ["repaired 1 tool call(s)", "closed interrupted turn"],
      recovered: true,
      interrupted: true,
    },
  },
  {
    name: "approval-pending",
    build: buildApprovalPending,
    expect: {
      actions: [
        "denied pending approval for write_file",
        "repaired 1 tool call(s)",
        "closed interrupted turn",
      ],
      recovered: true,
      interrupted: true,
    },
  },
  {
    name: "compaction-open",
    build: buildCompactionOpen,
    expect: {
      actions: ["marked interrupted compaction"],
      recovered: true,
      interrupted: false,
    },
  },
  {
    name: "half-turn-restart",
    build: buildHalfTurnRestart,
    expect: {
      actions: [
        "denied pending approval for read_file",
        "repaired 1 tool call(s)",
        "recovered partial assistant response",
        "closed interrupted turn",
        "marked interrupted compaction",
      ],
      recovered: true,
      interrupted: true,
    },
  },
];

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

  // ---- 确定性 id / 时钟（必须在 import session-store / session-recovery 之前打好补丁）----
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

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-session-resume-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  await mkdir(sessionsDir, { recursive: true });
  const file = path.join(sessionsDir, "session.jsonl");

  const { SessionStore } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "session-store.js")).href
  );
  const { recoverSession } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "session-recovery.js")).href
  );

  const store = await SessionStore.create(file, root);
  await scenario.build(store);
  await store.flush();
  await store.close();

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

  const sessionId = (await SessionStore.load(file)).id;
  const partialPath = path.join(sessionsDir, ".partial", `${sessionId}.json`);
  const partialBefore = (await exists(partialPath)) ? await fsp.readFile(partialPath, "utf8") : null;
  const before = substitute(await fsp.readFile(file, "utf8"));

  // ---- 进程重启：从磁盘重新加载同一个会话文件，再跑真实 recoverSession ----
  const markIds = uuidLog.length;
  const markDates = dateLog.length;
  const reopened = await SessionStore.load(file);
  const result = await recoverSession(reopened);
  const recoveryIds = uuidLog.slice(markIds);
  const recoveryDates = dateLog.slice(markDates);
  await reopened.close();

  const after = substitute(await fsp.readFile(file, "utf8"));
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
  assert(partialAfter === null, "重启后 partial 还在");

  // 目录树只关心 `.partial/` 目录（文件清掉、目录留下）；会话文件用占位符。
  const tree = { dirs: [], files: [] };
  for (const entry of await readdir(sessionsDir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      tree.dirs.push(entry.name);
      for (const nested of await readdir(path.join(sessionsDir, entry.name), {
        withFileTypes: true,
      })) {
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
    expect: scenario.expect,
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
        cases: scenarios.map((scenario) => ({
          name: scenario.name,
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
  const scratch = await mkdtemp(path.join(os.tmpdir(), "meow-session-resume-check-"));
  let mismatched = 0;
  for (const scenario of scenarios) {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", scenario.name],
      {
        stdio: "inherit",
        cwd: repoRoot,
        env: { ...process.env, MEOW_SESSION_RESUME_FIXTURES: scratch },
      },
    );
    if (result.status !== 0) throw new Error(`用例 ${scenario.name} 重录失败`);
    const expected = await fsp.readFile(
      path.join(nodeFixturesDir, `${scenario.name}.json`),
      "utf8",
    );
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
  process.stdout.write("all session-resume fixtures match\n");
} else {
  process.stderr.write("usage: node scripts/rust-session-resume-contract.mjs record|check\n");
  process.exit(1);
}
