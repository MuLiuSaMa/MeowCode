#!/usr/bin/env node
/**
 * 真实回合的事件线契约（`meowcode-rs/fixtures/turn/`）。
 *
 *   node scripts/rust-turn-contract.mjs record   起真实 `AgentRuntime`，用桩掉的 `fetch` 回放
 *                                                录制的 SSE 分块，跑完整个回合后落盘
 *   node scripts/rust-turn-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 为什么要有这一层：`scripts/rust-events-contract.mjs` 的样本是照 `types.ts` 的**声明顺序**
 * 拼的，而线上键序由 **emit 点的对象字面量**决定，两者有几处不同（`approval_required` 的
 * `callId` 在 `sessionId` 前、`usage` 的 `source` 在 `model` 前并多一个 `uncachedInputTokens`、
 * `turn_complete` 的 `durationMs`/`endedAt`/`turnUsage` 在 `files` 前、`tool_call_progress`
 * 的 `path` 在 `chars` 前）。这一层用真实 runtime 的 emit 钉住实际形状。
 *
 * 同时录下回合的**全部可观测副作用**，给 `meow-core` 的回合循环当契约：
 * - `events`：每条 `JSON.stringify(event)` 原文（未加 seq）；
 * - `frames`：同一批事件经 `server.ts` 的广播口径（`{ ...event, traceId }` 再 `{ ...event, seq }`）
 *   序列化后的原文；
 * - `requests`：每次模型请求的 URL 与**请求体原文**（fetch 桩里抓的）；
 * - `session`：回合结束后的会话文件（`<root>` 占位符替换掉临时目录）；
 * - `uuids` / `dates`：本回合消耗掉的 `randomUUID()` 与 `new Date().toISOString()` 序列，
 *   Rust 侧用同一串值回放，文件与事件才能逐字节比对。
 *
 * 确定性：`crypto.randomUUID` 换成计数器、`globalThis.Date` 换成脚本化时钟（与
 * `scripts/rust-session-contract.mjs` 同一套做法），模型流由 `fetch` 桩按用例回放，
 * 不连真实网络。
 */
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "turn");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
/** 真实墙钟：脚本化时钟只在 `new Date()` 时前进，轮询超时不能靠它。 */
const REAL_DATE = Date;

const TRACE_ID = "trace-contract";
const SESSION_ID = "sess-contract";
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

/**
 * 用例：`rounds` 是每一轮模型调用回放的帧；`prompt` 是用户消息；`workspaceFiles` 是回合前的
 * 工作区；`approval` 给定时在出现审批请求后按该决定结算。
 */
const cases = [
  {
    name: "text",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "say hi",
    workspaceFiles: { "a.txt": "hello\n" },
    rounds: [
      [...textRound(["Hello", "!"]), finalFrame("stop", {
        prompt_tokens: 30,
        completion_tokens: 2,
        total_tokens: 32,
      })],
    ],
  },
  {
    name: "read-tool",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "read a.txt and tell me",
    workspaceFiles: { "a.txt": "hello\n" },
    rounds: [
      [
        { choices: [{ delta: { role: "assistant", content: "I will read it." } }] },
        {
          choices: [
            {
              delta: {
                tool_calls: [
                  {
                    index: 0,
                    id: "call_1",
                    type: "function",
                    function: { name: "read_file", arguments: '{"path":"a.txt"}' },
                  },
                ],
              },
            },
          ],
        },
        finalFrame("tool_calls", {
          prompt_tokens: 100,
          completion_tokens: 20,
          total_tokens: 120,
        }),
      ],
      [...textRound(["Done."]), finalFrame("stop", {
        prompt_tokens: 200,
        completion_tokens: 5,
        total_tokens: 205,
      })],
    ],
  },
  {
    name: "empty",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "say nothing",
    workspaceFiles: { "a.txt": "hello\n" },
    rounds: [
      [finalFrame("stop", {
        prompt_tokens: 12,
        completion_tokens: 0,
        total_tokens: 12,
      })],
    ],
  },
  {
    name: "reconnect",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "say hi again",
    workspaceFiles: { "a.txt": "hello\n" },
    rounds: [
      { cut: true },
      [...textRound(["Recovered."]), finalFrame("stop", {
        prompt_tokens: 20,
        completion_tokens: 1,
        total_tokens: 21,
      })],
    ],
  },
  {
    name: "truncated",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "write a long story",
    workspaceFiles: { "a.txt": "hello\n" },
    rounds: [
      [...textRound(["Once upon"]), finalFrame("length", {
        prompt_tokens: 40,
        completion_tokens: 3,
        total_tokens: 43,
      })],
      [...textRound([" a time."]), finalFrame("stop", {
        prompt_tokens: 60,
        completion_tokens: 4,
        total_tokens: 64,
      })],
    ],
  },
  {
    name: "truncated-tool",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "read a.txt quickly",
    workspaceFiles: { "a.txt": "hello\n" },
    rounds: [
      [
        {
          choices: [
            {
              delta: {
                tool_calls: [
                  {
                    index: 0,
                    id: "call_1",
                    type: "function",
                    function: { name: "read_file", arguments: '{"path":"a.t' },
                  },
                ],
              },
            },
          ],
        },
        finalFrame("length", {
          prompt_tokens: 70,
          completion_tokens: 9,
          total_tokens: 79,
        }),
      ],
      [...textRound(["Skipped."]), finalFrame("stop", {
        prompt_tokens: 90,
        completion_tokens: 2,
        total_tokens: 92,
      })],
    ],
  },
  {
    name: "approval",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["write_file"],
    approvalMode: "ask",
    prompt: "write b.txt",
    workspaceFiles: { "a.txt": "hello\n" },
    approval: { approved: true },
    rounds: [
      [
        {
          choices: [
            {
              delta: {
                tool_calls: [
                  {
                    index: 0,
                    id: "call_1",
                    type: "function",
                    function: {
                      name: "write_file",
                      arguments: '{"path":"b.txt","content":"written\\n"}',
                    },
                  },
                ],
              },
            },
          ],
        },
        finalFrame("tool_calls", {
          prompt_tokens: 80,
          completion_tokens: 12,
          total_tokens: 92,
        }),
      ],
      [...textRound(["Written."]), finalFrame("stop", {
        prompt_tokens: 160,
        completion_tokens: 3,
        total_tokens: 163,
      })],
    ],
  },
];

// ───────────────────────────── record-one ─────────────────────────────

/** 真实 runtime 起一次回合并把可观测副作用落盘（子进程里跑，见 `record`）。 */
async function recordOne(name) {
  const testCase = cases.find((entry) => entry.name === name);
  if (!testCase) throw new Error(`未知用例：${name}`);

  // ---- 确定性 id / 时钟（必须在 import runtime 之前打好补丁）----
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

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-turn-${name}-`));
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
    // 这一轮模拟断流（重连用例）：只回一帧空增量、不给 `finish_reason` 也不给 `[DONE]`，
    // 读流在收尾时抛 `Model stream ended before completion`（可从流层重连的那种）。
    if (!Array.isArray(frames)) {
      return new Response(`data: ${JSON.stringify({ choices: [{ delta: {} }] })}

`, {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      });
    }
    return new Response(sse(frames), {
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

  await runtime.newSession(workspace);
  if (testCase.approvalMode) await runtime.setApprovalMode(testCase.approvalMode);
  // 先落标题：跳过首条消息触发的后台标题请求（它会额外消耗一次模型调用与一条事件）
  await runtime.current.appendTitle(testCase.title);

  const events = [];
  runtime.onEvent((event) => events.push(event));

  const running = runtime.prompt(testCase.prompt);
  if (testCase.approval) {
    const pending = await waitFor(() => runtime.pendingApproval);
    runtime.respondToApproval(pending.callId, testCase.approval);
  }
  await running;
  // 回合收尾后的落盘（metrics/turn_end/flush）在 finally 里，prompt() 返回即已完成
  await new Promise((resolve) => setTimeout(resolve, 50));

  const sessionFile = runtime.current.filePath;
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text.split(escapedRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  const sessionText = substitute(await readFile(sessionFile, "utf8"));

  const workspaceAfter = {};
  for (const file of await listFiles(workspace)) {
    workspaceAfter[file] = await readFile(path.join(workspace, file), "utf8");
  }

  // JSON 里的路径是转义过的（`C:\Users\...`），两种形态都要替换，否则 fixture 会带本机临时路径
  const frames = events.map((event, index) => ({
    traceId: TRACE_ID,
    seq: index + 1,
    json: substitute(JSON.stringify({ ...event, traceId: TRACE_ID, seq: index + 1 })),
  }));

  const fixture = {
    name: testCase.name,
    traceId: TRACE_ID,
    events: events.map((event) => substitute(JSON.stringify(event))),
    frames,
    requests: requests.map((request) => ({
      url: substitute(request.url),
      body: substitute(request.body),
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

async function listFiles(dir, prefix = "") {
  const found = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) found.push(...(await listFiles(path.join(dir, entry.name), relative)));
    else found.push(relative);
  }
  return found.sort();
}

async function waitFor(probe, timeoutMs = 5000) {
  // 脚本化时钟只在 `new Date()` 时前进：轮询超时必须用真实墙钟
  const start = REAL_DATE.now();
  while (REAL_DATE.now() - start < timeoutMs) {
    const value = probe();
    if (value) return value;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  throw new Error("waitFor timed out");
}

// ───────────────────────────── 入口 ─────────────────────────────

const [command, argument] = process.argv.slice(2);

if (command === "record-one") {
  await recordOne(argument);
} else if (command === "record") {
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    JSON.stringify(
      { provider: PROVIDER, sessionId: SESSION_ID, cases },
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
  process.stdout.write("turn contract ok\n");
} else {
  process.stderr.write("用法：node scripts/rust-turn-contract.mjs record|check\n");
  process.exit(2);
}
