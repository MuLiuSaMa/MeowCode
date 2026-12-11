#!/usr/bin/env node
/**
 * task 工具在回合里的真实契约（`meowcode-rs/fixtures/task/turn/`）。
 *
 *   node scripts/rust-task-turn-contract.mjs record   起真实 `AgentRuntime`（`enableTaskTool: true`），
 *                                                     用桩掉的 `fetch` 回放父/子两个 runtime 的模型流，
 *                                                     跑完「父回合调 task → 子 Agent 最小回合 → 结果回父回合」
 *   node scripts/rust-task-turn-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 录下来的东西：
 * - `events`：父 runtime 的 `onEvent` 流水（子 Agent 事件已按 `{ ...event, agentId, parentSessionId, agentDescription }`
 *   转发过），每条 `JSON.stringify(event)` 原文；
 * - `frames`：同一批事件经 `server.ts` 广播口径（`{ ...event, traceId, seq }`）序列化后的原文；
 * - `requests`：每次模型请求的 URL 与请求体原文（父/子 runtime 共用一个 fetch 桩，顺序即真实调用顺序）；
 * - `sessionFile`：父会话文件；`subagentSessions[]`：子会话文件（`<root>` 占位符替换临时目录）；
 * - `uuids` / `dates` / `nowMs`：本用例消耗的 `randomUUID()` / `new Date().toISOString()` /
 *   `Date.now()` 序列（Rust 侧回放同一串值，事件、时序与会话文件才能逐字节比对）。
 *
 * 确定性：`crypto.randomUUID` 换计数器、`globalThis.Date` 换脚本化时钟，模型流由 `fetch` 桩按
 * 用例回放，不连真实网络。所有时间戳 / id 都是脚本值，重复运行必须逐字节一致。
 */
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "task", "turn");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
const TRACE_ID = "trace-contract";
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

function sse(frames) {
  return frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
}

function textRound(chunks) {
  return chunks.map((chunk) => ({ choices: [{ delta: { role: "assistant", content: chunk } }] }));
}

function toolCallRound(id, name, args) {
  return [
    {
      choices: [
        {
          delta: {
            tool_calls: [
              {
                index: 0,
                id,
                type: "function",
                function: { name, arguments: JSON.stringify(args) },
              },
            ],
          },
        },
      ],
    },
  ];
}

function finalFrame(reason, usage) {
  return { choices: [{ delta: {}, finish_reason: reason }], ...(usage ? { usage } : {}) };
}

/**
 * 用例：`rounds` 是**跨父/子 runtime** 的模型请求回放（顺序 = 真实 fetch 调用顺序）。
 * `task` 是父回合第一轮发出的 task 工具入参。
 */
const cases = [
  {
    name: "task-tool",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file", "task"],
    prompt: "delegate reading a.txt",
    workspaceFiles: { "a.txt": "hello\n" },
    task: {
      description: "Read a.txt",
      prompt: "Read a.txt and report exactly its content.",
      agent_type: "explore",
    },
    rounds: [
      [
        ...toolCallRound("call_task", "task", {
          description: "Read a.txt",
          prompt: "Read a.txt and report exactly its content.",
          agent_type: "explore",
        }),
        finalFrame("tool_calls", { prompt_tokens: 120, completion_tokens: 18, total_tokens: 138 }),
      ],
      [...textRound(["a.txt says hello"]), finalFrame("stop", {
        prompt_tokens: 140,
        completion_tokens: 4,
        total_tokens: 144,
      })],
      [...textRound(["Done."]), finalFrame("stop", {
        prompt_tokens: 260,
        completion_tokens: 3,
        total_tokens: 263,
      })],
    ],
  },
];

// ───────────────────────────── record-one ─────────────────────────────

async function recordOne(name) {
  // 子 runtime 不继承父的 snapshots 选项，只能靠 env 关掉（否则子检查点会带 snapshot 引用）
  process.env.MEOWCODE_REWIND = "0";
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
  const msLog = [];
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
      const value = BASE_MS + clockIndex * 1000;
      msLog.push(value);
      return value;
    }
  }
  globalThis.Date = ScriptedDate;

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-task-turn-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  for (const [file, content] of Object.entries(testCase.workspaceFiles ?? {})) {
    await mkdir(path.dirname(path.join(workspace, file)), { recursive: true });
    await writeFile(path.join(workspace, file), content);
  }

  // ---- fetch 桩：按用例顺序回放父/子 runtime 的每一轮 ----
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
    enableTaskTool: true,
    allowedTools: testCase.tools,
  });

  await runtime.newSession(workspace);
  await runtime.current.appendTitle(testCase.title);

  const events = [];
  runtime.onEvent((event) => events.push(event));

  await runtime.prompt(testCase.prompt);
  // 回合收尾后的落盘（metrics/turn_end/flush）在 finally 里，prompt() 返回即已完成
  await new Promise((resolve) => setTimeout(resolve, 50));

  const parentFile = runtime.current.filePath;
  const parentSessionText = await readFile(parentFile, "utf8");
  const parentSession = parseSession(JSON.parse(parentSessionText.split("\n")[0]));
  const subagentDir = path.join(sessionsDir, "subagents", parentSession.id);
  const subagentFiles = (await listFiles(subagentDir)).filter((file) => file.endsWith(".jsonl"));
  const subagentSessions = [];
  for (const file of subagentFiles) {
    subagentSessions.push({
      id: path.basename(file, ".jsonl"),
      file: `sessions/subagents/${parentSession.id}/${file}`,
      content: await readFile(path.join(subagentDir, file), "utf8"),
    });
  }

  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text.split(escapedRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);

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
    sessionFile: substitute(parentSessionText),
    subagentSessions: subagentSessions.map((session) => ({
      ...session,
      content: substitute(session.content),
    })),
    uuids: [...uuidLog],
    dates: [...dateLog],
    nowMs: [...msLog],
    consumed: { uuids: uuidCounter, dates: clockIndex, nowMs: msLog.length },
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

function parseSession(header) {
  return { id: header.id };
}

async function listFiles(dir, prefix = "") {
  const found = [];
  let entries;
  try {
    entries = await readdir(dir, { withFileTypes: true });
  } catch {
    return found;
  }
  for (const entry of entries) {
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
  await writeFile(
    casesPath,
    JSON.stringify({ provider: PROVIDER, cases }, null, 2) + "\n",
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
  process.stdout.write("task turn contract ok\n");
} else {
  process.stderr.write("用法：node scripts/rust-task-turn-contract.mjs record|check\n");
  process.exit(2);
}
