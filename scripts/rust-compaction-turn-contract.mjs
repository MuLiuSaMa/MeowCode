#!/usr/bin/env node
/**
 * 回合内压缩的契约（`meowcode-rs/fixtures/context/compaction-turn/`）。
 *
 *   node scripts/rust-compaction-turn-contract.mjs record   起真实 `AgentRuntime`，桩掉 `fetch`
 *                                                          回放录制的 SSE 分块，跑完整个回合后落盘
 *   node scripts/rust-compaction-turn-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 这一层钉的是「压缩真的接进了回合循环」。Node 的触发点不是请求前预估，而是
 * **请求被服务商判为上下文溢出之后**（`agent-loop.ts:455` 的 `isContextOverflow`）：
 *
 *   1. 第 1 轮正式请求 → 413 / "prompt is too long" → `escalateOnOverflow`；
 *   2. `performCompaction`（`runtime.ts:7637`）→ `createCompactionSummary`（`compaction.ts:184`）
 *      另发一次摘要请求（复用前缀或专用摘要路径）；
 *   3. `commitCompaction`（`runtime.ts:7940`）落 `compaction_started` / `compaction_summary` /
 *      `context_note` / `compaction_end`，并把摘要插到重建消息的头部；
 *   4. 循环 `continue`，用重建后的消息重发正式请求（这一轮不再压缩：`escalation = 3`）。
 *
 * 两个用例：
 * - `compact-overflow`：摘要请求走「复用主前缀」路径（`tool_choice: "none"`，输入 = 主请求的
 *   system + 全量对话 + 末尾指令）；摘要有 `<analysis>` / `<summary>`，落盘前只留 `<summary>`；
 * - `compact-summary-fails`：窗口更小（摘要走 `fitSummaryInput` 专用路径），摘要请求返回 400
 *   → `performCompaction` 的 catch 走零模型兜底 `emergencyCompaction`：丢掉旧历史、落一条
 *   `HISTORY_DROPPED_SUMMARY`，回合继续。
 *
 * 确定性：`crypto.randomUUID` 换成计数器、`globalThis.Date` 换成脚本化时钟（与
 * `scripts/rust-governance-turn-contract.mjs` 同一套做法）。录制时还会算出 `hostUuids`：
 * 只挑回合循环真正会向宿主索取的那串 uuid（每一轮的 roundId 与 compactionId，按发生顺序），
 * Rust 侧照它排队 —— 会话 id / turnId / 条目 id / 每次 HTTP 尝试的 x-request-id 都不重放。
 */
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "context", "compaction-turn");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
/** 真实墙钟：脚本化时钟只在 `new Date()` 时前进，轮询超时不能靠它。 */
const REAL_DATE = Date;

const TRACE_ID = "trace-compaction";
const BASE_MS = REAL_DATE.parse("2026-01-01T00:00:00.000Z");

/** `data: {…}\n\n` 序列拼接；最后一帧 `[DONE]`。 */
function sse(frames) {
  return frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
}

function finalFrame(reason, usage) {
  return { choices: [{ delta: {}, finish_reason: reason }], ...(usage ? { usage } : {}) };
}

/** 固定的长文本：`<label>-0000 …`，每行定宽，方便估算与肉眼核对。 */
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
 * 20 条纯文本问答（约 15k token）：够长到 `recentKeptMessages` 只留下尾部几条，
 * 摘要因此必须覆盖一个真实的旧前缀。刻意不放工具消息 —— 溢出降级梯的 stage 1/2
 * （抽尾 / 工具纪要）在这个夹具里必须是 no-op，才能直接落到 stage 3 的全量压缩。
 */
function longHistory(count, lines = 30) {
  const messages = [];
  for (let index = 0; index < count; index += 1) {
    const question = `question-${String(index).padStart(2, "0")}`;
    const answer = `answer-${String(index).padStart(2, "0")}`;
    messages.push(userTurn(question, lines));
    messages.push(assistantTurn(answer, lines));
  }
  return messages;
}

const SUMMARY_TEXT = `<analysis>
The user asked for a repository migration and the assistant inspected the build.
</analysis>
<summary>
1. Goal and intent: finish the Rust migration of the turn loop.
2. Progress: history reviewed, two files touched.
3. Files and code sections: src/agent/runtime.ts:7637 (performCompaction).
4. Errors and fixes: none.
5. Commands and results: cargo test -p meow-core passed.
6. Decisions and constraints: no git operations.
7. Pending tasks: wire the compaction summary.
8. Current work: writing this handoff.
9. Next step: rerun the turn with the summary inserted.
</summary>`;

const SUMMARY_PLAIN = SUMMARY_TEXT.split("\n")
  .filter((line) => !line.startsWith("<analysis>") && !line.startsWith("</analysis>"))
  .join("\n");

function summaryFrames() {
  // 分块故意切在标签中间：解析必须是「拼完再摘」，不能靠单帧形状
  const cuts = [0, 40, 120, 260, 420, 700, SUMMARY_PLAIN.length];
  const frames = [];
  for (let index = 0; index < cuts.length - 1; index += 1) {
    const chunk = SUMMARY_PLAIN.slice(cuts[index], cuts[index + 1]);
    if (!chunk) continue;
    frames.push({ choices: [{ delta: { role: "assistant", content: chunk } }] });
  }
  frames.push(
    finalFrame("stop", {
      prompt_tokens: 12100,
      completion_tokens: 220,
      total_tokens: 12320,
      prompt_tokens_details: { cached_tokens: 0 },
    }),
  );
  return frames;
}

const cases = [
  {
    name: "compact-overflow",
    title: "Compaction turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["write_file"],
    prompt: "continue the migration",
    approvalMode: "auto",
    // 窗口 32k、输出 8k：摘要（2k）与复用前缀（全量对话）能一起塞进窗口 → 复用路径
    contextWindow: 32768,
    maxTokens: 8192,
    history: longHistory(10, 30),
    // 三次请求：正式（413）→ 摘要 → 正式（重建后重发）
    rounds: [
      "overflow",
      { frames: summaryFrames() },
      {
        frames: [
          { choices: [{ delta: { role: "assistant", content: "Done." } }] },
          finalFrame("stop", {
            prompt_tokens: 7420,
            completion_tokens: 2,
            total_tokens: 7422,
            prompt_tokens_details: { cached_tokens: 0 },
          }),
        ],
      },
    ],
    expectSummaryMode: "reuse",
    expectEmergency: false,
  },
  {
    name: "compact-summary-fails",
    title: "Compaction turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["write_file"],
    prompt: "continue the migration",
    approvalMode: "auto",
    // 窗口 8k：复用前缀塞不下 → 专用摘要路径（fitSummaryInput）；摘要请求 400 → 零模型兜底
    contextWindow: 8192,
    maxTokens: 2048,
    history: longHistory(5, 30),
    rounds: [
      "overflow",
      { status: 400, body: '{"error":{"message":"summary model rejected the request"}}' },
      {
        frames: [
          { choices: [{ delta: { role: "assistant", content: "Done." } }] },
          finalFrame("stop", {
            prompt_tokens: 3100,
            completion_tokens: 2,
            total_tokens: 3102,
            prompt_tokens_details: { cached_tokens: 0 },
          }),
        ],
      },
    ],
    expectSummaryMode: "dedicated",
    expectEmergency: true,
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

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-compaction-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  await writeFile(path.join(workspace, "a.txt"), filler("a-file", 20));

  // ---- fetch 桩：按用例回放每一次 HTTP 请求 ----
  const requests = [];
  let roundIndex = 0;
  globalThis.fetch = async (url, init) => {
    requests.push({ url: String(url), body: init?.body ? String(init.body) : "" });
    const step = testCase.rounds[Math.min(roundIndex, testCase.rounds.length - 1)];
    roundIndex += 1;
    if (step === "overflow") {
      return new Response(
        '{"error":{"message":"prompt is too long: 41234 tokens > 32768 maximum","type":"invalid_request_error"}}',
        { status: 413, headers: { "content-type": "application/json" } },
      );
    }
    if (step.status) {
      return new Response(step.body, {
        status: step.status,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(sse(step.frames), {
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

  await runtime.newSession(workspace, { approvalMode: testCase.approvalMode });
  await runtime.current.appendTitle(testCase.title);
  for (const message of testCase.history ?? []) {
    await runtime.current.appendMessage(message);
  }
  await runtime.current.flush();

  const events = [];
  runtime.onEvent((event) => events.push(event));

  await runtime.prompt(testCase.prompt);
  await new Promise((resolve) => setTimeout(resolve, 50));

  const requestBodies = requests.map((request) => ({
    url: String(request.url),
    body: JSON.parse(request.body),
  }));

  // 录制即断言：压缩没触发 / 摘没插进去的 fixture 不能悄悄过关
  const assert = (condition, message) => {
    if (!condition) throw new Error(`[${name}] ${message}`);
  };
  assert(requestBodies.length === 3, `请求条数应为 3（正式→摘要→正式），实际 ${requestBodies.length}`);
  const summaryBody = requestBodies[1].body;
  const retryBody = requestBodies[2].body;
  assert(
    summaryBody.messages.some(
      (message) =>
        typeof message.content === "string" &&
        message.content.includes("Create a compact handoff summary"),
    ),
    "第 2 条请求不是摘要请求",
  );
  if (testCase.expectSummaryMode === "reuse") {
    assert(summaryBody.tool_choice === "none", "复用前缀的摘要请求应带 tool_choice: none");
    assert(
      summaryBody.messages.length === requestBodies[0].body.messages.length + 1,
      "复用前缀的摘要输入应是「全量对话 + 末尾指令」",
    );
  } else {
    assert(summaryBody.tool_choice === undefined, "专用摘要路径不应带 tool_choice");
    assert(
      summaryBody.messages[0].role === "system" &&
        summaryBody.messages[0].content.startsWith("Create a compact handoff summary"),
      "专用摘要路径的 system 应是 COMPACTION_SYSTEM_PROMPT",
    );
  }
  const retryTexts = retryBody.messages.map((message) =>
    typeof message.content === "string" ? message.content : "",
  );
  assert(
    retryTexts.some((text) => text.startsWith("Earlier conversation summary:")),
    "重发请求的头部没有压缩载体",
  );
  assert(
    testCase.expectEmergency
      ? retryTexts.some((text) => text.includes("Earlier history was dropped without a summary"))
      : retryTexts.some((text) => text.includes("1. Goal and intent")),
    testCase.expectEmergency ? "兜底摘要没有落成丢弃说明" : "摘要正文没有进入重发请求",
  );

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

  // 回合循环向宿主索取的 uuid：每一轮的 roundId（每次 `stream()` 取一个，失败的也取）
  // 与压缩的 compactionId。前者在 usage 事件的 roundId 里，后者在 compaction_started 条目里；
  // 按录制顺序排出来就是 Rust 侧 `host.next_uuid()` 的队列。其余 uuid（会话 id、turnId、
  // 条目 id、x-request-id）不是回合循环要的，Rust 侧不重放。
  const entries = sessionText
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
  const hostIdSet = new Set();
  for (const event of events) {
    if (event.type === "usage" && event.roundId) hostIdSet.add(event.roundId);
  }
  for (const entry of entries) {
    if (entry.type === "compaction_started") hostIdSet.add(entry.compactionId);
  }
  const hostUuids = uuidLog.filter((value) => hostIdSet.has(value));
  if (hostUuids.length !== hostIdSet.size) {
    throw new Error(
      `[${name}] host uuid 归类失败：${hostIdSet.size} 个已知、录制到 ${hostUuids.length} 个`,
    );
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
    hostUuids,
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
    JSON.stringify(
      { generatedBy: "scripts/rust-compaction-turn-contract.mjs", cases: serializable },
      null,
      2,
    ) + "\n",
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
  process.stdout.write("compaction turn contract ok\n");
} else {
  process.stderr.write("用法：node scripts/rust-compaction-turn-contract.mjs record|check\n");
  process.exit(2);
}
