#!/usr/bin/env node
/**
 * 半截回答检查点（partial checkpoint）契约（`meowcode-rs/fixtures/partial/`）。
 *
 *   node scripts/rust-partial-contract.mjs record   起真实 `AgentRuntime`，用桩掉的 `fetch` 回放
 *                                                  录制好的 SSE 分块，跑完整个回合后落盘
 *   node scripts/rust-partial-contract.mjs check    重跑并与已录制的 fixture 比对
 *
 * 钉住的东西（对应 `src/agent/session-store.ts` 的 `writePartial` / `clearPartial` 与
 * `src/agent/runtime.ts` 的 `startPartialRound` / `appendPartialDelta` / `finishPartialRound` /
 * `finalizePartial`）：
 * - `partialOps`：`.partial/<会话 id>.json` 的**原子写原文序列**——每次写都把 tmp 文件的内容
 *   （重命名前的原始字节）与路径一起记下来，谁先谁后就是线上的真实顺序；
 * - `tree`：回合结束后 `<root>/sessions` 的目录树（`.partial/` 目录会留下，文件被清掉）；
 * - `sessionFile` / `events` / `requests`：整份会话文件、逐条事件原文、每次请求体；
 * - `storeIds` / `storeDates`：**存储层**按真实顺序消耗掉的 uuid 与时间戳。
 *   这两串是 Rust 侧回放的脚本源：条目 id、partial 的 tmp 后缀、`updatedAt` 都在里面，
 *   与 `sessionFile` 的条目 id 反推出来的一致。
 *
 * 确定性：`crypto.randomUUID` 换成计数器、`globalThis.Date` 换成脚本化时钟（与
 * `scripts/rust-turn-contract.mjs` 同一套做法），模型流由 `fetch` 桩按用例回放，不连真实网络。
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
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "partial");
const nodeFixturesDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
const PID_PLACEHOLDER = "<pid>";
/** 真实墙钟：脚本化时钟只在 `new Date()` 时前进，轮询超时不能靠它。 */
const REAL_DATE = Date;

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

function reasoningRound(chunks) {
  return chunks.map((chunk) => ({ choices: [{ delta: { role: "assistant", reasoning_content: chunk } }] }));
}

function finalFrame(reason, usage) {
  return { choices: [{ delta: {}, finish_reason: reason }], ...(usage ? { usage } : {}) };
}

/**
 * 用例：`rounds` 是每一轮模型调用回放的帧；`{ error }` 标记该轮在吐出已给帧之后**流中断**。
 *
 * 分块长度是刻意选的：`appendPartialDelta` 的闸门是「距上次写 < 1s 且长度增长 < 2048」，
 * 所以 2100 / 2100 两段会各触发一次落盘，中间的小尾巴不写。
 */
const LONG = "A".repeat(2100);
const cases = [
  {
    name: "text",
    title: "Partial turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "write a long answer",
    workspaceFiles: { "a.txt": "hello\n" },
    writes: 1,
    rounds: [
      [
        ...textRound([LONG]),
        finalFrame("stop", { prompt_tokens: 40, completion_tokens: 9, total_tokens: 49 }),
      ],
    ],
  },
  {
    name: "reasoning",
    title: "Partial turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "think then answer",
    workspaceFiles: { "a.txt": "hello\n" },
    writes: 1,
    rounds: [
      [
        { choices: [{ delta: { role: "assistant", reasoning_content: LONG } }] },
        finalFrame("stop", { prompt_tokens: 60, completion_tokens: 4, total_tokens: 64 }),
      ],
    ],
  },
  {
    name: "error",
    title: "Partial turn",
    systemPrompt: "SYSTEM PROMPT",
    tools: ["read_file"],
    prompt: "answer then die",
    workspaceFiles: { "a.txt": "hello\n" },
    writes: 1,
    rounds: [[...textRound([LONG]), { error: "stream exploded" }]],
  },
];

// ───────────────────────────── record-one ─────────────────────────────

/** 真实 runtime 起一次回合并把 partial 相关的可观测副作用落盘（子进程里跑，见 `record`）。 */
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

  const root = await mkdtemp(path.join(os.tmpdir(), `meow-partial-${name}-`));
  const sessionsDir = path.join(root, "sessions");
  const workspace = path.join(root, "workspace");
  await mkdir(sessionsDir, { recursive: true });
  await mkdir(workspace, { recursive: true });
  for (const [file, content] of Object.entries(testCase.workspaceFiles ?? {})) {
    await mkdir(path.dirname(path.join(workspace, file)), { recursive: true });
    await writeFile(path.join(workspace, file), content);
  }

  // ---- partial 目录的写 / 删抓在文件系统层：rename 之前把 tmp 的原文读出来 ----
  const partialOps = [];
  const partialMarker = `${path.sep}.partial${path.sep}`;
  const isPartial = (target) => String(target).includes(partialMarker);
  const originalRename = fsp.rename.bind(fsp);
  fsp.rename = async (from, to) => {
    if (isPartial(to)) {
      partialOps.push({ op: "write", path: String(to), tmp: String(from), content: await fsp.readFile(from, "utf8") });
    }
    return originalRename(from, to);
  };
  const originalUnlink = fsp.unlink.bind(fsp);
  fsp.unlink = async (target) => {
    let failure = null;
    try {
      await originalUnlink(target);
    } catch (error) {
      failure = error;
    }
    if (isPartial(target)) partialOps.push({ op: "remove", path: String(target), ok: !failure });
    if (failure) throw failure;
  };

  // ---- fetch 桩：按用例回放每一轮的分块（`{ error }` 用例在吐完帧后断流）----
  const requests = [];
  let roundIndex = 0;
  globalThis.fetch = async (url, init) => {
    requests.push({ url: String(url), body: init?.body ? String(init.body) : "" });
    const frames = testCase.rounds[Math.min(roundIndex, testCase.rounds.length - 1)];
    roundIndex += 1;
    const encoder = new TextEncoder();
    // 逐帧 `pull`：错误必须在消费者**读完已入队的帧之后**才抛，否则队列会被丢弃
    const chunks = frames
      .filter((frame) => !frame.error)
      .map((frame) => `data: ${JSON.stringify(frame)}\n\n`);
    const failure = frames.find((frame) => frame.error);
    let sent = 0;
    const stream = new ReadableStream({
      pull(controller) {
        if (sent < chunks.length) {
          controller.enqueue(encoder.encode(chunks[sent]));
          sent += 1;
          return;
        }
        if (failure) {
          controller.error(new Error(failure.error));
          return;
        }
        if (sent === chunks.length) {
          controller.enqueue(encoder.encode("data: [DONE]\n\n"));
          sent += 1;
          return;
        }
        controller.close();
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
  const sessionId = runtime.current.id;
  const escapedRoot = root.split("\\").join("\\\\");
  const substitute = (text) =>
    text
      .split(escapedRoot)
      .join(ROOT_PLACEHOLDER)
      .split(root)
      .join(ROOT_PLACEHOLDER)
      .split(String(process.pid))
      .join(PID_PLACEHOLDER);
  const readText = async (file) => substitute(await fsp.readFile(file, "utf8"));

  const sessionText = await readText(sessionFile);
  const sessionName = path.basename(sessionFile);
  // `.readstate/`（已读区间快照）是另一条契约，这里只钉 partial 与 `.partial/` 目录；
  // 会话文件名带时间戳 slug，用 `<sessionFile>` 占位，Rust 侧用同一个占位比对。
  const tree = { dirs: [], files: [] };
  for (const entry of await readdir(sessionsDir, { withFileTypes: true })) {
    const relative = entry.name;
    if (entry.isDirectory()) {
      if (relative === ".readstate") continue;
      tree.dirs.push(relative);
      for (const nested of await readdir(path.join(sessionsDir, entry.name), { withFileTypes: true })) {
        const nestedPath = `${relative}/${nested.name}`;
        if (nested.isDirectory()) tree.dirs.push(nestedPath);
        else tree.files.push(nestedPath);
      }
    } else {
      tree.files.push(relative === sessionName ? "<sessionFile>" : relative);
    }
  }
  tree.dirs.sort();
  tree.files.sort();

  const eventJson = events.map((event) => substitute(JSON.stringify(event)));
  const turnComplete = events.find((event) => event.type === "turn_complete");
  const errorEvent = events.find((event) => event.type === "error");
  const recordedOps = partialOps.map((op) =>
    op.op === "write"
      ? {
          op: "write",
          path: substitute(op.path),
          tmp: substitute(op.tmp),
          content: substitute(op.content),
        }
      : { op: "remove", path: substitute(op.path), ok: op.ok },
  );

  // ---- 存储层消耗掉的 id / 时间戳：按 dateLog 的真实顺序合并条目与 partial 写 ----
  const entries = sessionText
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
  const timeline = [];
  for (const entry of entries) {
    const iso = entry.timestamp ?? entry.createdAt;
    const index = dateLog.indexOf(iso);
    if (index < 0) throw new Error(`条目时间戳不在 dateLog 里：${iso}`);
    const id = entry.id;
    // 头部行的 id 就是会话 uuid 本身；其余条目的 id 是 `newEntryId()` 的 16 码元产物
    const uuid =
      entry.type === "session"
        ? id
        : `${id.slice(0, 8)}-${id.slice(8, 12)}-${id.slice(12, 16)}-8000-000000000000`;
    if (entry.type !== "session" && uuid.replace(/-/g, "").slice(0, 16) !== id) {
      throw new Error(`条目 id 反推不回 uuid：${id}（type=${entry.type}）`);
    }
    timeline.push({ index, uuid, iso });
  }
  for (const op of recordedOps) {
    if (op.op !== "write") continue;
    const payload = JSON.parse(op.content);
    const index = dateLog.indexOf(payload.updatedAt);
    if (index < 0) throw new Error(`partial.updatedAt 不在 dateLog 里：${payload.updatedAt}`);
    const suffix = path.basename(op.tmp).split(".").at(-2);
    timeline.push({
      index,
      uuid: `${suffix}-0000-4000-8000-000000000000`,
      iso: payload.updatedAt,
    });
  }
  if (!turnComplete) throw new Error("缺 turn_complete");
  const endedIndex = dateLog.indexOf(turnComplete.endedAt);
  if (endedIndex < 0) throw new Error(`turn_complete.endedAt 不在 dateLog 里：${turnComplete.endedAt}`);
  timeline.push({ index: endedIndex, uuid: null, iso: turnComplete.endedAt });
  timeline.sort((left, right) => left.index - right.index);
  for (let index = 1; index < timeline.length; index += 1) {
    if (timeline[index].index === timeline[index - 1].index) {
      throw new Error(`时间戳被用了两次：${timeline[index].iso}`);
    }
  }

  const writes = recordedOps.filter((op) => op.op === "write").length;
  if (writes !== testCase.writes) {
    throw new Error(`用例 ${name} 录到 ${writes} 次 partial 写，期望 ${testCase.writes}`);
  }
  if (recordedOps.at(-1)?.op !== "remove") {
    throw new Error(`用例 ${name} 收尾没有清掉 partial`);
  }

  const fixture = {
    name: testCase.name,
    provider: PROVIDER,
    prompt: testCase.prompt,
    systemPrompt: testCase.systemPrompt,
    tools: testCase.tools,
    sessionId,
    sessionFile: sessionText,
    events: eventJson,
    requests: requests.map((request) => ({
      url: substitute(request.url),
      body: substitute(request.body),
    })),
    partialOps: recordedOps,
    tree,
    errorMessage: errorEvent?.message,
    storeIds: timeline.filter((item) => item.uuid).map((item) => item.uuid),
    storeDates: timeline.map((item) => item.iso),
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

// ───────────────────────────── 入口 ─────────────────────────────

const [command, argument] = process.argv.slice(2);

if (command === "record-one") {
  await recordOne(argument);
} else if (command === "record") {
  await mkdir(nodeFixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    JSON.stringify({ provider: PROVIDER, cases }, null, 2) +
      "\n",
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
      recorded = await fsp.readFile(target, "utf8");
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
    const after = await fsp.readFile(target, "utf8");
    if (after !== before) {
      mismatched += 1;
      process.stderr.write(`用例 ${testCase.name} 与录制不一致\n`);
    }
    await writeFile(target, before);
  }
  if (mismatched) process.exit(1);
  process.stdout.write("partial contract ok\n");
} else {
  process.stderr.write("用法：node scripts/rust-partial-contract.mjs record|check\n");
  process.exit(2);
}
