#!/usr/bin/env node
/**
 * 回合内上下文治理的契约（`meowcode-rs/fixtures/context/turn/`）。
 *
 *   node scripts/rust-governance-turn-contract.mjs record   起真实 `AgentRuntime`，桩掉 `fetch`
 *                                                          回放录制的 SSE 分块，跑完整个回合后落盘
 *   node scripts/rust-governance-turn-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 这一层要钉的是「治理真的接进了回合循环」：`agent-loop.ts` 每轮请求前会
 * `repairToolPairs` → `clampOutputTokens` → `trimMessages` → 再 `clampOutputTokens`，
 * `runtime.ts` 的 `stream()` 再记一次前缀快照，`recordUsage` 用快照喂 `classifyCache`。
 * 纯函数层的逐字节对齐在 `fixtures/context/`（`scripts/rust-context-contract.mjs`）；
 * 这里录的是**回合里实际发出去的请求体与事件**：
 *
 * - `trim-long`：预置多轮历史 + 大工具输出，窗口调小到必须裁剪；第 1 轮请求里应能看到
 *   旧工具输出被抽头尾（`chars trimmed`）、后面的轮次整单元丢弃；
 * - `trim-short`：同样的 provider 与工具、短历史，一条消息都不该动（对照组）。
 *
 * 确定性：`crypto.randomUUID` 换成计数器、`globalThis.Date` 换成脚本化时钟（与
 * `scripts/rust-turn-contract.mjs` 同一套做法）。Rust 侧用同样的计数器与「`new Date()`
 * 才前进」的时钟回放，因此 id / 时间戳 / 事件字节都能逐字节比对。
 */
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "context", "turn");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
/** 真实墙钟：脚本化时钟只在 `new Date()` 时前进，轮询超时不能靠它。 */
const REAL_DATE = Date;

const TRACE_ID = "trace-governance";
const BASE_MS = REAL_DATE.parse("2026-01-01T00:00:00.000Z");

/** `data: {…}\n\n` 序列拼接；最后一帧 `[DONE]`。 */
function sse(frames) {
  return frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
}

function textRound(chunks) {
  return chunks.map((chunk) => ({ choices: [{ delta: { role: "assistant", content: chunk } }] }));
}

function finalFrame(reason, usage) {
  return { choices: [{ delta: {}, finish_reason: reason }], ...(usage ? { usage } : {}) };
}

function toolCallFrame(id, name, args) {
  return {
    choices: [
      {
        delta: {
          tool_calls: [{ index: 0, id, type: "function", function: { name, arguments: args } }],
        },
      },
    ],
  };
}

/** 确定性长文本：`<label>-0000 …`，每行固定宽度，方便估算与肉眼核对。 */
function filler(label, lines, width = 100) {
  const rows = [];
  for (let index = 0; index < lines; index += 1) {
    const head = `${label}-${String(index).padStart(4, "0")} `;
    rows.push(head + "x".repeat(Math.max(1, width - head.length)));
  }
  return rows.join("\n");
}

function userTurn(label, lines) {
  return { role: "user", content: filler(label, lines) };
}

function assistantTurn(label, lines) {
  return { role: "assistant", content: filler(label, lines) };
}

/**
 * 预置历史：4 组大问答（注定被整单元丢弃）+ 一组「读过大文件」的工具轮（会被抽头尾）
 * + 一条收尾回答。
 *
 * 工具轮放在**倒数第二个单元之前**：`trimMessages` 的轻量压缩档只动「最近 2 个单元之外」
 * 的工具输出，而整单元丢弃是从最旧的往前扔 —— 两档在同一次请求里都能看到。
 */
const LONG_HISTORY = [
  userTurn("early-question", 60),
  assistantTurn("early-answer", 60),
  userTurn("second-question", 60),
  assistantTurn("second-answer", 60),
  userTurn("third-question", 60),
  assistantTurn("third-answer", 60),
  userTurn("fourth-question", 60),
  assistantTurn("fourth-answer", 60),
  userTurn("read-request", 12),
  {
    role: "assistant",
    content: "",
    tool_calls: [
      {
        id: "call_hist_1",
        type: "function",
        function: { name: "read_file", arguments: '{"path":"history.txt"}' },
      },
    ],
  },
  { role: "tool", content: filler("history-file", 90), tool_call_id: "call_hist_1", name: "read_file" },
  assistantTurn("read-answer", 20),
];

const SHORT_HISTORY = [userTurn("short-question", 4), assistantTurn("short-answer", 4)];

const cases = [
  {
    name: "trim-long",
    title: "Governance turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["write_file"],
    prompt: "keep going",
    approvalMode: "ask",
    // 两轮写工具各要一次审批（脚本按顺序放行）
    approvals: [{ approved: true }, { approved: true }],
    contextWindow: 8000,
    maxTokens: 1024,
    history: LONG_HISTORY,
    workspaceFiles: { "a.txt": filler("a-file", 40), "b.txt": filler("b-file", 30) },
    // 期望：第 1 轮请求已经裁剪过（历史被丢 / 工具输出被抽头尾）
    expectTrimmed: true,
    rounds: [
      [
        ...textRound(["Working."]),
        toolCallFrame(
          "call_1",
          "write_file",
          JSON.stringify({ path: "out-a.txt", content: "written-a" + String.fromCharCode(10) }),
        ),
        finalFrame("tool_calls", { prompt_tokens: 1800, completion_tokens: 20, total_tokens: 1820 }),
      ],
      [
        ...textRound(["Checking more."]),
        toolCallFrame(
          "call_2",
          "write_file",
          JSON.stringify({ path: "out-b.txt", content: "written-b" + String.fromCharCode(10) }),
        ),
        finalFrame("tool_calls", {
          prompt_tokens: 2200,
          completion_tokens: 20,
          total_tokens: 2220,
          prompt_tokens_details: { cached_tokens: 2000 },
        }),
      ],
      [
        ...textRound(["Done."]),
        finalFrame("stop", {
          prompt_tokens: 2600,
          completion_tokens: 5,
          total_tokens: 2605,
          prompt_tokens_details: { cached_tokens: 0 },
        }),
      ],
    ],
  },
  {
    name: "trim-short",
    title: "Governance turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["write_file"],
    prompt: "say hi",
    approvalMode: "auto",
    contextWindow: 8000,
    maxTokens: 1024,
    history: SHORT_HISTORY,
    workspaceFiles: { "a.txt": filler("a-file", 40) },
    expectTrimmed: false,
    rounds: [
      [...textRound(["Hi."]), finalFrame("stop", {
        prompt_tokens: 1800,
        completion_tokens: 3,
        total_tokens: 1803,
      })],
    ],
  },
];

function providerFor(testCase) {
  return {
    id: "p",
    name: "P",
    protocol: "openai-chat-completions",
    baseUrl: "http://localhost/v1",
    apiKey: "contract-key",
    model: "m",
    contextWindow: testCase.contextWindow,
    maxTokens: testCase.maxTokens,
  };
}

// ───────────────────────────── record-one ─────────────────────────────

/** 真实 runtime 起一次回合并把可观测副作用落盘（子进程里跑，见 `record`）。 */
async function recordOne(name) {
  const testCase = cases.find((entry) => entry.name === name);
  if (!testCase) throw new Error(`未知用例：${name}`);

  // ---- 确定性 id / 时钟（必须在 import runtime 之前打好补丁）----
  const uuidLog = [];
  let uuidCounter = 0;
  crypto.randomUUID = () => {
    const value = `${String(uuidCounter++).padStart(8, "0")}-0000-4000-8000-000000000000`;
    uuidLog.push(value);
    return value;
  };
  syncBuiltinESMExports();

  const dateLog = [];
  let clockIndex = 0;
  class ScriptedDate extends REAL_DATE {
    constructor(...args) {
      if (args.length === 0) {
        const ms = BASE_MS + clockIndex++ * 1000;
        dateLog.push(new REAL_DATE(ms).toISOString());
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

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-governance-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  for (const [file, content] of Object.entries(testCase.workspaceFiles ?? {})) {
    await mkdir(path.dirname(path.join(workspace, file)), { recursive: true });
    await writeFile(path.join(workspace, file), content);
  }

  // ---- fetch 桩：按用例回放每一轮的分块 ----
  const requests = [];
  let roundIndex = 0;
  globalThis.fetch = async (url, init) => {
    requests.push({ url: String(url), body: init?.body ? String(init.body) : "" });
    const frames = testCase.rounds[Math.min(roundIndex, testCase.rounds.length - 1)];
    roundIndex += 1;
    return new Response(sse(frames), {
      status: 200,
      headers: { "content-type": "text/event-stream" },
    });
  };

  const { AgentRuntime } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "runtime.js")).href
  );

  const runtime = new AgentRuntime({
    providers: [providerFor(testCase)],
    sessionsDir,
    homeDir: root,
    workspace,
    systemPrompt: testCase.systemPrompt,
    systemSegments: [],
    injectInstructions: false,
    memory: false,
    distill: false,
    learning: false,
    snapshots: { enabled: false },
    enableTaskTool: false,
    allowedTools: testCase.tools,
  });

  await runtime.newSession(workspace, testCase.approvalMode ? { approvalMode: testCase.approvalMode } : undefined);
  // 先落标题：跳过首条消息触发的后台标题请求（它会额外消耗一次模型调用与一条事件）
  await runtime.current.appendTitle(testCase.title);
  // 预置历史：直接写消息条目，不发请求、不发事件 —— 回合开始时它就是 session.effectiveMessages
  for (const message of testCase.history ?? []) {
    await runtime.current.appendMessage(message);
  }
  await runtime.current.flush();

  const events = [];
  runtime.onEvent((event) => events.push(event));

  const running = runtime.prompt(testCase.prompt);
  if (testCase.approvals) {
    for (const decision of testCase.approvals) {
      const pending = await waitFor(() => runtime.pendingApproval);
      runtime.respondToApproval(pending.callId, decision);
    }
  }
  await running;
  // 回合收尾后的落盘（metrics/turn_end/flush）在 finally 里，prompt() 返回即已完成
  await new Promise((resolve) => setTimeout(resolve, 50));

  const requestBodies = requests.map((request) => ({
    url: String(request.url),
    body: JSON.parse(request.body),
  }));
  // 录制即断言：否则「长对话没触发裁剪」的 fixture 会悄悄变成第二个对照组
  const { estimateMessagesTokens, estimateToolDefinitionsTokens } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "agent", "context.js")).href
  );
  const first = requestBodies[0].body;
  const expectedCount = (testCase.history?.length ?? 0) + 2;
  if (process.env.DEBUG_GOVERNANCE) {
    process.stdout.write(
      `  ${name}: 预置历史 ${expectedCount - 2} 条，估算 ${estimateMessagesTokens(
        [...(testCase.history ?? []), { role: "user", content: testCase.prompt }],
      )} tokens，工具 ${estimateToolDefinitionsTokens(first.tools)}\n`,
    );
  }
  if (testCase.expectTrimmed) {
    if (first.messages.length >= expectedCount) {
      throw new Error(
        `${name}: 第 1 轮没有裁剪（messages=${first.messages.length}，预置历史+system+user=${expectedCount}）`,
      );
    }
    if (!JSON.stringify(first.messages).includes("chars trimmed")) {
      throw new Error(`${name}: 第 1 轮没有出现工具输出抽头尾（chars trimmed）`);
    }
  } else if (first.messages.length !== expectedCount) {
    throw new Error(
      `${name}: 对照组被裁剪了（messages=${first.messages.length}，期望 ${expectedCount}）`,
    );
  }
  if (requests.length !== testCase.rounds.length) {
    throw new Error(`${name}: 请求次数 ${requests.length} 与回放轮次 ${testCase.rounds.length} 不一致`);
  }
  for (const request of requestBodies) {
    process.stdout.write(
      `  ${name}: messages=${request.body.messages.length} max_tokens=${request.body.max_tokens}\n`,
    );
  }

  const sessionFile = runtime.current.filePath;
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text.split(escapedRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  const sessionText = substitute(await readFile(sessionFile, "utf8"));

  const workspaceAfter = {};
  for (const file of await listFiles(workspace)) {
    if (file.startsWith(".meowcode/")) continue;
    workspaceAfter[file] = await readFile(path.join(workspace, file), "utf8");
  }

  const fixture = {
    name: testCase.name,
    traceId: TRACE_ID,
    events: events.map((event) => substitute(JSON.stringify(event))),
    requests: requestBodies.map((request) => ({
      url: substitute(request.url),
      body: substitute(JSON.stringify(request.body)),
    })),
    sessionFile: sessionText,
    workspace: workspaceAfter,
    uuids: [...uuidLog],
    dates: [...dateLog],
    consumed: { uuids: uuidCounter, dates: clockIndex },
  };
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    path.join(nodeFixturesDir, `${testCase.name}.json`),
    JSON.stringify(fixture, null, 2) + "\n",
  );

  await runtime.close?.().catch(() => undefined);
  await rm(root, { recursive: true, force: true });
  process.exit(0);
}

async function waitFor(probe, timeoutMs = 5000) {
  const start = REAL_DATE.now();
  while (REAL_DATE.now() - start < timeoutMs) {
    const value = probe();
    if (value) return value;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  throw new Error("waitFor timed out");
}

async function listFiles(dir, prefix = "") {
  const found = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) found.push(...(await listFiles(path.join(dir, entry.name), relative)));
    else found.push(relative);
  }
  return found.sort();
}

// ───────────────────────────── 入口 ─────────────────────────────

const [command, argument] = process.argv.slice(2);

if (command === "record-one") {
  await recordOne(argument);
} else if (command === "record") {
  await mkdir(nodeFixturesDir, { recursive: true });
  const serializable = cases.map((testCase) => ({
    ...testCase,
    provider: providerFor(testCase),
  }));
  await writeFile(
    casesPath,
    JSON.stringify({ generatedBy: "scripts/rust-governance-turn-contract.mjs", cases: serializable }, null, 2) + "\n",
  );
  for (const testCase of cases) {
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", testCase.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${testCase.name} 录制失败`);
    process.stdout.write(`recorded ${testCase.name}\n`);
  }
} else if (command === "check") {
  let mismatched = 0;
  for (const testCase of cases) {
    const target = path.join(nodeFixturesDir, `${testCase.name}.json`);
    let recorded;
    try {
      recorded = await readFile(target, "utf8");
    } catch {
      throw new Error(`缺少 ${target}，先跑 record`);
    }
    const before = recorded;
    const result = spawnSync(
      process.execPath,
      [fileURLToPath(import.meta.url), "record-one", testCase.name],
      { stdio: "inherit", cwd: repoRoot },
    );
    if (result.status !== 0) throw new Error(`用例 ${testCase.name} 重跑失败`);
    const after = await readFile(target, "utf8");
    if (after !== before) {
      mismatched += 1;
      process.stderr.write(`用例 ${testCase.name} 与录制不一致\n`);
    }
    await writeFile(target, before);
  }
  if (mismatched) process.exit(1);
  process.stdout.write("governance turn contract ok\n");
} else {
  process.stderr.write("用法：node scripts/rust-governance-turn-contract.mjs record|check\n");
  process.exit(2);
}
