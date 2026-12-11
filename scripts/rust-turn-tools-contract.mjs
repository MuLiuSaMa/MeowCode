#!/usr/bin/env node
/**
 * `run_command` 在回合里的真实契约（`meowcode-rs/fixtures/turn-tools/`）。
 *
 *   node scripts/rust-turn-tools-contract.mjs record   起真实 `AgentRuntime`，用桩掉的 `fetch`
 *                                                     回放模型流，跑完「模型调 run_command →
 *                                                     工具执行 → 结果回模型 → 收尾」
 *   node scripts/rust-turn-tools-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 为什么单独一层：`fixtures/tool-exec/run-command.json` 钉的是 `executeTool` 的**工具结果**，
 * 而宿主还要负责「结果怎么进事件流、怎么回给模型」。这一层录的是整条回合：
 * - `events`：`onEvent` 流水，每条 `JSON.stringify(event)` 原文（工具事件的顺序与内容）；
 * - `frames`：同一批事件经 `server.ts` 广播口径（`{ ...event, traceId, seq }`）的原文；
 * - `requests`：每次模型请求的 URL 与请求体原文（第二次请求里能看到 run_command 的 stdout）；
 * - `sessionFile`：回合结束后的会话文件（`<root>` 占位符替换掉临时目录）；
 * - `uuids` / `dates` / `nowMs`：本用例消耗的 `randomUUID()` / `new Date().toISOString()` /
 *   `Date.now()` 序列，Rust 侧回放同一串值才能逐字节比对事件。
 *
 * 确定性：`crypto.randomUUID` 换计数器、`globalThis.Date` 换脚本化时钟，命令是 `echo`
 * （或 `node -e` 的固定退出码），不连网络、不写工作区。
 */
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "turn-tools");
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
 * 用例：`rounds` 是每一轮模型调用回放的帧；`tool` 是模型第一轮发出的工具调用入参。
 * `command` 只用于文档与断言的可读性。
 */
const cases = [
  {
    name: "run-command",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["run_command"],
    prompt: "run echo hello",
    workspaceFiles: { "a.txt": "hello\n" },
    tool: { id: "call_cmd", name: "run_command", args: { command: "echo hello" } },
    rounds: [
      [
        ...toolCallRound("call_cmd", "run_command", { command: "echo hello" }),
        finalFrame("tool_calls", { prompt_tokens: 90, completion_tokens: 14, total_tokens: 104 }),
      ],
      [...textRound(["Done."]), finalFrame("stop", {
        prompt_tokens: 180,
        completion_tokens: 3,
        total_tokens: 183,
      })],
    ],
  },
  {
    name: "run-command-exit",
    title: "Contract turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["run_command"],
    prompt: "run a command that fails",
    workspaceFiles: { "a.txt": "hello\n" },
    tool: {
      id: "call_cmd",
      name: "run_command",
      args: { command: 'node -e "process.exit(3)"' },
    },
    rounds: [
      [
        ...toolCallRound("call_cmd", "run_command", {
          command: 'node -e "process.exit(3)"',
        }),
        finalFrame("tool_calls", { prompt_tokens: 90, completion_tokens: 16, total_tokens: 106 }),
      ],
      [...textRound(["Exit code 3."]), finalFrame("stop", {
        prompt_tokens: 190,
        completion_tokens: 4,
        total_tokens: 194,
      })],
    ],
  },
];

// ───────────────────────────── record-one ─────────────────────────────

async function recordOne(name) {
  const testCase = cases.find((entry) => entry.name === name);
  if (!testCase) throw new Error(`未知用例：${name}`);

  // ---- 确定性 id / 时钟（必须在 import runtime 之前打好补丁）----
  const RealDate = Date;
  const uuidLog = [];
  let uuidCounter = 0;
  let atomicCounter = 0;
  crypto.randomUUID = () => {
    // `writeJsonAtomic` 的 tmp 文件名也要唯一，但它不进任何录制字段；而它的**次数**
    // 取决于 2s 索引防抖定时器有没有在进程退出前触发（慢机器上会多一次），
    // 让它跟回放的 uuid 序列分开发号，录制才不会随机器负载漂移。
    if ((new Error().stack ?? "").includes("atomic-json")) {
      return `a0000000-0000-4000-8000-${String(atomicCounter++).padStart(12, "0")}`;
    }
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

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-turn-tools-${name}-`));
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
  // 先落标题：跳过首条消息触发的后台标题请求（它会额外消耗一次模型调用与一条事件）
  await runtime.current.appendTitle(testCase.title);

  const events = [];
  runtime.onEvent((event) => events.push(event));

  await runtime.prompt(testCase.prompt);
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
    platform: process.platform,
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
  process.stdout.write("turn tools contract ok\n");
} else {
  process.stderr.write("用法：node scripts/rust-turn-tools-contract.mjs record|check\n");
  process.exit(2);
}
