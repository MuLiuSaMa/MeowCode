#!/usr/bin/env node
/**
 * `POST /session/prompt` 的契约 fixtures（`meowcode-rs/fixtures/prompt-route/`）。
 *
 *   node scripts/rust-prompt-route-contract.mjs record   起真实 Node 服务端（`dist/server/server.js`）
 *                                                        逐个跑用例，把状态码、`content-type` /
 *                                                        `cache-control`、响应体原文与回合落盘的关键
 *                                                        字段写进 `cases.json`
 *   node scripts/rust-prompt-route-contract.mjs check    重跑并与 `cases.json` 逐字节比对
 *
 * 为什么要有这一层：`server.ts:3082` 的分支有一串前置校验（附加解析 → 消息非空 → sessionId →
 * runtime → queueId → 压缩 → 视觉 / PDF 模态 → 长度上限），任一顺序错了状态码或错误码就会
 * 漂移；成功分支是 **202 立刻返回**、回合在后台跑，所以「回合真的起来了」不能只看响应，还要
 * 看会话文件里的 `turn_start` / `turn_end`。
 *
 * 模型是**桩 provider**：本脚本自己起一个只回固定 SSE 的 HTTP 服务（或挂起不回），
 * `MEOWCODE_PROVIDERS` 指过去。回合内容因此完全确定。
 *
 * 每个用例一份全新的临时根 + 一个全新的 Node 进程：
 *  - `session.create` 为真时先 `POST /session/new`（可带 `approvalMode`），拿到 `filePath`；
 *  - `session.file` 给定时直接用脚本里现成的会话文件（当前用例只用到 API 建的会话）；
 *  - 响应体里的临时根替换成 `<root>`。
 *
 * 回合观测（`expect.turn`）只取稳定字段，不取 id / 时间戳 / 用量：
 *  - `turnStarts`：每条的 `text?` / `queueId?` / `providerId` / `model` / `approvalMode`；
 *  - `turnEnds`：每条的 `status`；
 *  - `queued`：`queued_prompt` 条目的 `queueId` / `text`（Node 在同会话运行中会把排队项落盘；
 *    Rust 侧的内存队列暂无这一条，用例可以先不比对它，见 `expect.turn.queued === undefined`）。
 */
import { fork } from "node:child_process";
import http from "node:http";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "prompt-route");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "prompt-route-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const PROVIDER_ID = "p";
const MODEL = "m";
const MAX_PROMPT_TEXT_CHARS = 1_000_000;

const TEXT_FRAMES = [
  { choices: [{ delta: { role: "assistant", content: "Hi" } }] },
  {
    choices: [{ delta: {}, finish_reason: "stop" }],
    usage: { prompt_tokens: 12, completion_tokens: 1, total_tokens: 13 },
  },
];

/** 桩 provider：`mode=text` 回一段固定 SSE，`mode=hang` 只写响应头、永不出数据。 */
function startStubProvider(mode) {
  const pending = [];
  const server = http.createServer((request, response) => {
    request.resume();
    response.writeHead(200, {
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
      connection: "keep-alive",
    });
    if (mode === "hang") {
      response.write(": waiting\n\n");
      pending.push(response);
      return;
    }
    for (const frame of TEXT_FRAMES) response.write(`data: ${JSON.stringify(frame)}\n\n`);
    response.write("data: [DONE]\n\n");
    response.end();
  });
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      resolve({
        port: address.port,
        close: () =>
          new Promise((done) => {
            for (const response of pending.splice(0)) {
              if (!response.writableEnded && !response.destroyed) response.end();
            }
            server.closeAllConnections?.();
            server.close(() => done());
          }),
      });
    });
  });
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

const CASES = [
  {
    // 成功分支：202 先回，回合在后台跑完（turn_start + turn_end 都在盘上）。
    name: "prompt.accepted",
    provider: "text",
    session: { create: true },
    body: { message: "say hi" },
    observeTurn: true,
  },
  {
    // 参数缺失：只有空白消息 → 400 invalid_request（`server.ts:3090`）。
    name: "prompt.message-missing",
    provider: "text",
    session: { create: true },
    body: { message: "   " },
  },
  {
    // sessionId 类型不对：typeof 不是 string → 400（`server.ts:3105`）。
    name: "prompt.session-id-invalid",
    provider: "text",
    session: { create: true },
    body: { message: "hi", sessionId: 42 },
  },
  {
    // 未知会话：runtime 里找不到 → 404 session_not_found（`server.ts:3109`）。
    name: "prompt.unknown-session",
    provider: "text",
    session: { create: true },
    body: { message: "hi", sessionId: "not-a-session" },
  },
  {
    // 没有任何会话：409 no_session（`server.ts:3116`）。
    name: "prompt.no-session",
    provider: "text",
    body: { message: "hi" },
  },
  {
    // queueId 非法：有会话之后才校验 → 400（`server.ts:3120`）。
    name: "prompt.queue-id-invalid",
    provider: "text",
    session: { create: true },
    body: { message: "hi", queueId: "  " },
  },
  {
    // 会话忙：同会话运行中再发一条 → 仍然 202（Node 排队，不拒绝）。
    name: "prompt.busy",
    provider: "hang",
    session: { create: true },
    body: { message: "long task" },
    then: { body: { message: "queued task", queueId: "q-1" } },
    observeBusy: true,
  },
  {
    // 只读模式：模式不改变路由响应，但 turn_start 的 approvalMode 必须是 read-only。
    name: "prompt.read-only",
    provider: "text",
    session: { create: true, approvalMode: "read-only" },
    body: { message: "inspect only" },
    observeTurn: true,
  },
  {
    // 超长：1,000,001 个字符 → 413 prompt_too_large，文案里有千分位。
    name: "prompt.too-large",
    provider: "text",
    session: { create: true },
    body: { messageRepeat: ["a", MAX_PROMPT_TEXT_CHARS + 1] },
  },
];

// ---------------------------------------------------------------------------
// 起服务端 / 造会话
// ---------------------------------------------------------------------------

function buildEnv(root, token, providerPort) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  const providers = providerPort
    ? JSON.stringify([
        {
          id: PROVIDER_ID,
          name: "Stub",
          protocol: "openai-chat-completions",
          baseUrl: `http://127.0.0.1:${providerPort}/v1`,
          apiKey: "contract-key",
          model: MODEL,
          contextWindow: 128000,
          maxTokens: 4096,
        },
      ])
    : "[]";
  return {
    ...env,
    MEOWCODE_HOME_DIR: root,
    USERPROFILE: root,
    HOME: root,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: token,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
    MEOWCODE_PROVIDER_ID: providerPort ? PROVIDER_ID : "",
    MEOWCODE_PROVIDERS: providers,
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_MARKETPLACE_DIR: "",
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
  };
}

function startNodeServer(env) {
  const child = fork(serverScript, [], {
    cwd: repoRoot,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
  });
  let stderr = "";
  child.stdout.resume();
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4_000);
  });
  const exited = new Promise((resolve) => child.once("exit", resolve));
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`Agent server not ready in 20s\n${stderr}`)),
      20_000,
    );
    child.on("message", (message) => {
      if (message?.type !== "ready" || !message.url) return;
      clearTimeout(timer);
      resolve(message.url);
    });
    void exited.then((code) => {
      clearTimeout(timer);
      reject(new Error(`Agent server exited before ready (${code})\n${stderr}`));
    });
  });
  return { child, ready, exited, stderr: () => stderr };
}

async function request(baseUrl, pathname, body, method = "POST") {
  const response = await fetch(`${baseUrl}${pathname}`, {
    method,
    headers: { authorization: `Bearer ${TOKEN}`, "content-type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  const text = await response.text();
  return {
    status: response.status,
    contentType: response.headers.get("content-type"),
    cacheControl: response.headers.get("cache-control"),
    bodyText: text,
    json: (() => {
      try {
        return text ? JSON.parse(text) : null;
      } catch {
        return null;
      }
    })(),
  };
}

async function createSession(baseUrl, root, approvalMode) {
  const workspace = path.join(root, "workspace");
  await mkdir(workspace, { recursive: true });
  const response = await request(baseUrl, "/session/new", {
    cwd: workspace,
    ...(approvalMode ? { approvalMode } : {}),
  });
  if (response.status !== 200) {
    throw new Error(`/session/new failed: ${response.status} ${response.bodyText}`);
  }
  return response.json;
}

async function waitFor(read, timeoutMs, label) {
  const started = Date.now();
  for (;;) {
    const value = await read();
    if (value !== null) return value;
    if (Date.now() - started > timeoutMs) throw new Error(`Timed out waiting for ${label}.`);
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

async function sessionEntries(filePath) {
  let text;
  try {
    text = await readFile(filePath, "utf8");
  } catch {
    return [];
  }
  const entries = [];
  for (const line of text.split(/\r?\n/)) {
    if (!line.trim()) continue;
    try {
      entries.push(JSON.parse(line));
    } catch {
      // 正在写的最后一行
    }
  }
  return entries;
}

/** 回合观测：只取稳定字段（id / timestamp 每次都不同）。 */
function observeTurn(entries) {
  const turnStarts = [];
  const turnEnds = [];
  const queued = [];
  for (const entry of entries) {
    if (entry.type === "turn_start") {
      turnStarts.push(pick(entry, ["text", "queueId", "providerId", "model", "approvalMode"]));
    } else if (entry.type === "turn_end") {
      turnEnds.push(pick(entry, ["status"]));
    } else if (entry.type === "queued_prompt") {
      queued.push(pick(entry, ["queueId", "text"]));
    }
  }
  return { turnStarts, turnEnds, queued };
}

/** 按给定键序取值；`undefined` 的键不出现（与 JSON.stringify 丢 undefined 一致）。 */
function pick(entry, keys) {
  const out = {};
  for (const key of keys) {
    if (entry[key] !== undefined) out[key] = entry[key];
  }
  return out;
}

function replaceRoot(value, root) {
  if (typeof value === "string") {
    const jsonRoot = JSON.stringify(root).slice(1, -1);
    return value.split(jsonRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  }
  if (Array.isArray(value)) return value.map((item) => replaceRoot(item, root));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = replaceRoot(item, root);
    return out;
  }
  return value;
}

function expandBody(body) {
  if (body?.messageRepeat) {
    const [char, count] = body.messageRepeat;
    return { message: char.repeat(count) };
  }
  return body;
}

// ---------------------------------------------------------------------------
// 跑一个用例
// ---------------------------------------------------------------------------

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-prompt-route-"));
  const provider = testCase.provider ? await startStubProvider(testCase.provider) : null;
  const env = buildEnv(root, TOKEN, provider?.port ?? null);
  const server = startNodeServer(env);
  try {
    const baseUrl = await server.ready;
    let session = null;
    if (testCase.session?.create) {
      session = await createSession(baseUrl, root, testCase.session.approvalMode);
    }
    const first = await request(baseUrl, "/session/prompt", expandBody(testCase.body));
    const expect = {
      status: first.status,
      contentType: first.contentType,
      cacheControl: first.cacheControl,
      bodyText: replaceRoot(first.bodyText, root),
    };

    if (testCase.then) {
      // 同会话第二条：等第一条真的进入运行态再发，才叫「会话忙」。
      if (testCase.observeBusy) {
        await waitFor(
          async () => {
            const info = await request(baseUrl, "/session", undefined, "GET");
            const running = info.json?.runningSessionIds ?? [];
            return running.includes(session.id) ? true : null;
          },
          10_000,
          "the first turn to start",
        );
      }
      const second = await request(baseUrl, "/session/prompt", expandBody(testCase.then.body));
      expect.second = {
        status: second.status,
        contentType: second.contentType,
        cacheControl: second.cacheControl,
        bodyText: replaceRoot(second.bodyText, root),
      };
    }

    if (testCase.observeTurn) {
      const filePath = session.filePath;
      const entries = await waitFor(
        async () => {
          const current = await sessionEntries(filePath);
          return current.some((entry) => entry.type === "turn_end") ? current : null;
        },
        20_000,
        "the turn to finish",
      );
      expect.turn = replaceRoot(observeTurn(entries), root);
    }

    return replaceRoot(expect, root);
  } finally {
    // 挂起的 provider 会让回合一直跑：先放掉响应再关服务端。
    if (provider) await provider.close();
    server.child.kill("SIGTERM");
    await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 10_000))]);
    if (server.child.exitCode === null) server.child.kill("SIGKILL");
    await rm(root, { recursive: true, force: true });
  }
}

// ---------------------------------------------------------------------------
// record / check
// ---------------------------------------------------------------------------

async function record() {
  const recorded = [];
  for (const testCase of CASES) {
    recorded.push({ ...testCase, expect: await recordCase(testCase) });
    console.log(`recorded ${testCase.name}`);
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases: recorded }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} cases to ${path.relative(repoRoot, casesPath).split(path.sep).join("/")}`,
  );
}

function firstDifference(expected, actual) {
  const expectedBytes = Buffer.from(expected, "utf8");
  const actualBytes = Buffer.from(actual, "utf8");
  const shared = Math.min(expectedBytes.length, actualBytes.length);
  let offset = 0;
  while (offset < shared && expectedBytes[offset] === actualBytes[offset]) offset += 1;
  if (offset === expectedBytes.length && offset === actualBytes.length) return "";
  const slice = (bytes) => {
    const start = Math.max(0, offset - 60);
    const end = Math.min(bytes.length, offset + 60);
    return bytes.subarray(start, end).toString("utf8");
  };
  return `first difference at byte ${offset} (expected ${expectedBytes.length} bytes, got ${actualBytes.length})\n  expected …${slice(expectedBytes)}…\n  actual   …${slice(actualBytes)}…`;
}

function compareResponse(prefix, actual, want, problems) {
  if (!want) return;
  if (actual.status !== want.status) problems.push(`${prefix}status ${actual.status} != ${want.status}`);
  for (const key of ["contentType", "cacheControl"]) {
    if (actual[key] !== want[key]) problems.push(`${prefix}${key} ${actual[key]} != ${want[key]}`);
  }
  if (actual.bodyText !== want.bodyText) {
    problems.push(`${prefix}body drifted\n${firstDifference(want.bodyText, actual.bodyText)}`);
  }
}

async function check() {
  const expected = JSON.parse(await readFile(casesPath, "utf8"));
  if (expected.token !== TOKEN) throw new Error(`${casesPath} was recorded with another token`);
  let failures = 0;
  for (const testCase of expected.cases) {
    const actual = await recordCase(testCase);
    const want = testCase.expect;
    const problems = [];
    compareResponse("", actual, want, problems);
    compareResponse("second ", actual.second, want.second, problems);
    if (want.turn) {
      const observed = {
        turnStarts: (actual.turn?.turnStarts ?? []).slice(0, want.turn.turnStarts.length),
        turnEnds: (actual.turn?.turnEnds ?? []).slice(0, want.turn.turnEnds.length),
      };
      if (JSON.stringify(observed) !== JSON.stringify({
        turnStarts: want.turn.turnStarts,
        turnEnds: want.turn.turnEnds,
      })) {
        problems.push(
          `turn drifted\n  expected ${JSON.stringify(want.turn)}\n  actual   ${JSON.stringify(observed)}`,
        );
      }
    }
    if (problems.length) {
      failures += 1;
      console.error(`${testCase.name}:\n  ${problems.join("\n  ")}`);
      continue;
    }
    console.log(`ok ${testCase.name}`);
  }
  if (failures > 0) {
    throw new Error(`${failures} of ${expected.cases.length} cases drifted; re-run \`record\``);
  }
  console.log(`all ${expected.cases.length} cases match the recording byte for byte`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-prompt-route-contract.mjs <record|check>");
  process.exitCode = 1;
}
