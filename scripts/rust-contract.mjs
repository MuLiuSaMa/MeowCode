#!/usr/bin/env node
/**
 * Rust 旁路的契约 fixtures（`meowcode-rs/fixtures/`）。
 *
 *   node scripts/rust-contract.mjs write     重新生成合成会话 `sessions/*.jsonl` 与用例表 `cases.json`
 *   node scripts/rust-contract.mjs record    用 Node 服务端逐个跑用例，把响应录到 `node/<name>.json`
 *                                             （先 `pnpm build:agent`）
 *
 * Rust 侧的契约测试（`meowcode-rs/meow-server/tests/contract.rs`）读同一份 `cases.json` 与录制结果，
 * 逐字段比对。改了 Node 端的只读路由：先跑 `record` 更新录制，再看 Rust 测试是否还绿——
 * 还绿说明两边仍然一致，红了就是行为漂移。
 *
 * 会话是合成的，不包含任何真实对话：覆盖标题、工具消息占号、中文、worktree、超长消息截断、
 * emoji、多窗口命中、CRLF + 撕裂尾行、空会话、坏文件。行尾是测试内容的一部分（CRLF 那个文件），
 * 所以由脚本显式写出，并在 `.gitattributes` 里对 `meowcode-rs/fixtures/**` 关闭了行尾转换。
 *
 * 每个用例都用一个全新的 Node 进程 + 一份全新的会话副本录制：`reindexed` 这类计数与
 * 「进程内是否已经建过缓存」有关，只有首次调用的状态才是两边可比的。
 */
import { fork } from "node:child_process";
import { randomBytes } from "node:crypto";
import { copyFile, mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures");
const sessionsSource = path.join(fixturesDir, "sessions");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const SESSIONS_PLACEHOLDER = "<sessions>";
/** Rust 侧测试用的令牌；录制时 Node 也认它。 */
const TOKEN = "contract-token";

// ---- 合成会话 ----

const entry = (value) => JSON.stringify(value);

function message(id, parentId, timestamp, role, content, extra = {}) {
  return entry({ type: "message", id, parentId, timestamp, message: { role, content }, ...extra });
}

/** 把多行拼成一个文件：`lines` 每行一条 JSON，`trailing` 是故意写一半的最后一条（不带换行）。 */
function sessionFile(lines, { eol = "\n", trailing = "" } = {}) {
  return lines.map((line) => line + eol).join("") + trailing;
}

function echoSession() {
  const base = Date.UTC(2026, 10, 6, 10, 0, 0, 0);
  const at = (seconds) => new Date(base + seconds * 1000).toISOString();
  const lines = [
    entry({ type: "session", version: 1, id: "sess-echo", cwd: "D:\\echo", createdAt: at(0) }),
    // 回合一：有文件改动、带快照的自动检查点、主对话与标题生成两种用量
    entry({ type: "turn_start", turnId: "t1", parentId: null, timestamp: at(0), text: "summarize the parser results" }),
    message("e1", null, at(1), "user", "summarize the parser results"),
    entry({ type: "usage", id: "u1", parentId: "e1", timestamp: at(2), roundId: "r1", turnId: "t1", inputTokens: 1200, outputTokens: 80, cacheReadTokens: 1024, cacheWriteTokens: 0 }),
    entry({ type: "usage", id: "u2", parentId: "e1", timestamp: at(2.5), roundId: "r1", turnId: "t1", source: "title", inputTokens: 50, outputTokens: 5, cacheReadTokens: 0 }),
    entry({ type: "file_change", id: "f1", parentId: "e1", timestamp: at(3), path: "src/a.ts", operation: "edit_file", diff: "+ x\n- y\n+ z", before: "y", after: "x\nz" }),
    entry({ type: "checkpoint", id: "cp1", parentId: "e1", timestamp: at(3.5), label: "before edit", auto: true, turnId: "t1", fileChanges: [{ path: "src/a.ts", operation: "edit_file", added: 2, removed: 1 }], snapshot: { count: 2, bytes: 4096, dir: "cp1" } }),
    message("e2", "e1", at(40), "assistant", "Done: the parser results are summarized."),
    entry({ type: "turn_end", turnId: "t1", parentId: "e2", timestamp: at(42.25), status: "completed" }),
    // 旧文件只有摘要条目、没有 started 标记：按摘要条目的位置视为已完成
    entry({ type: "compaction_summary", id: "cs0", parentId: "e2", timestamp: at(43), summary: "Old-style summary without a started marker." }),
    // 回合二：内联图片 + 落盘引用并存（回放要剥掉 base64）、工具消息占号、35 条用量样本（只回最后 30 条）
    entry({ type: "turn_start", turnId: "t2", parentId: "e2", timestamp: at(300) }),
    message("e3", "e2", at(301), "user", "second turn with an image"),
    message("e4", "e3", at(302), "user", "look at this", {
      images: [{ mimeType: "image/png", data: "iVBORw0KGgo=" }],
      imageRefs: [{ file: "sess-echo/e4-img0.png", mimeType: "image/png" }],
    }),
    message("e5", "e4", at(303), "tool", "tool output"),
  ];
  for (let index = 0; index < 34; index += 1) {
    lines.push(entry({
      type: "usage", id: `u-t2-${index}`, parentId: "e5", timestamp: at(304 + index), roundId: `r-${index}`, turnId: "t2",
      inputTokens: 900 + index, outputTokens: 45, cacheReadTokens: index * 3, tokensPerSecond: 12.5 + index / 10,
    }));
  }
  lines.push(
    entry({ type: "turn_end", turnId: "t2", parentId: "e5", timestamp: at(345.5), status: "completed" }),
    // 新式压缩（started → summary → end）与一个没收尾的压缩点、压缩质量观测。
    // 不放 native_compaction：Node 切换到带它的会话时要比对 provider，而录制环境没有配置模型
    entry({ type: "compaction_started", id: "c1", parentId: "e5", timestamp: at(350), compactionId: "c1", messageIndex: 3 }),
    entry({ type: "compaction_summary", id: "cs1", parentId: "e5", timestamp: at(351), summary: "Earlier discussion about the parser." }),
    entry({ type: "compaction_end", id: "ce1", parentId: "e5", timestamp: at(352), compactionId: "c1", status: "completed" }),
    entry({ type: "compaction_started", id: "c2", parentId: "e5", timestamp: at(354), compactionId: "c2" }),
    entry({ type: "compaction_quality", id: "cq1", parentId: "e5", timestamp: at(355), compactionId: "c1", baselineCount: 4, rereadPaths: ["src/a.ts"], windowTurns: 2 }),
    // 没有快照、auto 为 false 的手动检查点
    entry({ type: "checkpoint", id: "cp2", parentId: "e5", timestamp: at(356), auto: false, fileChanges: [] }),
  );
  return sessionFile(lines);
}

function syntheticSessions() {
  const gammaDoc = ["😀 needle one ", "z".repeat(93), " needle two ", "z".repeat(93), " needle three ", "z".repeat(93), " needle four"].join("");
  const tooLongDoc = `${"a".repeat(8_100)}needle after the cut${"b".repeat(900)}`;
  return {
    "2026-11-01T08-00-00-000Z_D-alpha.jsonl": sessionFile([
      entry({ type: "session", version: 1, id: "sess-alpha", cwd: "D:\\alpha", createdAt: "2026-11-01T08:00:00.000Z" }),
      message("m1", null, "2026-11-01T08:00:01.000Z", "user", "Plan the parser refactor for session-store"),
      entry({ type: "tool_call_started", id: "t1", parentId: "m1", timestamp: "2026-11-01T08:00:02.000Z", tool: "read_file", input: { path: "src/agent/session-store.ts" } }),
      message("m2", "m1", "2026-11-01T08:00:03.000Z", "tool", "file contents mentioning the word parser as tool output"),
      message("m3", "m1", "2026-11-01T08:00:04.000Z", "assistant", "I read session-store.ts. The Parser needs to be split.\n\nSecond   line with   spaces and a tab\there."),
      entry({ type: "usage", id: "u1", parentId: "m3", timestamp: "2026-11-01T08:00:04.500Z", roundId: "r1", inputTokens: 10, outputTokens: 5 }),
      entry({ type: "title", id: "t", parentId: "m3", timestamp: "2026-11-01T08:00:05.000Z", title: "Parser planning" }),
      message("m4", "m3", "2026-11-01T08:00:06.000Z", "user", "Thanks, remember the parser plan"),
    ]),
    "2026-11-02T09-30-00-000Z_D-beta.jsonl": sessionFile([
      entry({
        type: "session", version: 1, id: "sess-beta", cwd: "D:\\beta", createdAt: "2026-11-02T09:30:00.000Z",
        worktree: {
          sourceCwd: "D:\\beta", repoRoot: "D:\\repo", path: "D:\\wt\\beta-1", branch: "meowcode/beta-1",
          baseSha: "abc123def456", createdAt: "2026-11-02T09:30:00.000Z",
        },
      }),
      message("b1", null, "2026-11-02T09:30:05.000Z", "user", "把会话索引改成增量解析，避免每 2 秒重解析整个文件"),
      message("b2", "b1", "2026-11-02T09:30:09.000Z", "assistant", "好的，索引增量化之后单次对账从 28ms 降到 1ms。"),
      entry({ type: "title", id: "bt", parentId: "b2", timestamp: "2026-11-02T09:30:10.000Z", title: "增量索引" }),
      message("b3", "b2", "2026-11-02T09:30:12.000Z", "user", "继续"),
      // content 是数组（分块）：不是字符串，不进索引，但占一个 messageIndex
      message("b4", "b3", "2026-11-02T09:30:20.000Z", "assistant", [{ type: "text", text: "分块内容不进索引，但占一个 messageIndex" }]),
    ]),
    "2026-11-03T00-00-00-000Z_D-crlf.jsonl": sessionFile([
      entry({ type: "session", version: 1, id: "sess-crlf", cwd: "D:\\crlf", createdAt: "2026-11-03T00:00:00.000Z" }),
      message("c1", null, "2026-11-03T00:00:01.000Z", "user", "A needle written with CRLF line endings"),
      entry({ type: "title", id: "ct", parentId: "c1", timestamp: "2026-11-03T00:00:02.000Z", title: "CRLF session" }),
    ], { eol: "\r\n", trailing: '{"type":"message","id":"torn"' }),
    "2026-11-04T12-00-00-000Z_D-gamma.jsonl": sessionFile([
      entry({ type: "session", version: 1, id: "sess-gamma", cwd: "D:\\gamma", createdAt: "2026-11-04T12:00:00.000Z" }),
      // 9021 个字符：needle 落在 8000 的截断线之后，进不了索引
      message("g1", null, "2026-11-04T12:00:01.000Z", "user", tooLongDoc),
      message("g2", "g1", "2026-11-04T12:00:02.000Z", "assistant", gammaDoc),
      message("g3", "g2", "2026-11-04T12:00:03.000Z", "user", "   "),
      message("g4", "g3", "2026-11-04T12:00:04.000Z", "user", "only Needle once here with trailing spaces   "),
    ]),
    "2026-11-05T00-00-00-000Z_D-delta.jsonl": sessionFile([
      entry({ type: "session", version: 1, id: "sess-delta", cwd: "D:\\delta", createdAt: "2026-11-05T00:00:00.000Z" }),
      message("d1", null, "2026-11-05T00:00:01.000Z", "user", "a single needle in a newer session"),
    ]),
    // 条目类型齐全的会话：给 /session/messages 的 8 个投影当素材。
    // 刻意不含「没收尾的回合」——Node 加载时会为它补写 turn_end，而 Rust 读的是磁盘原样。
    "2026-11-06T10-00-00-000Z_D-echo.jsonl": echoSession(),
    "2026-10-01T00-00-00-000Z_D-empty.jsonl": sessionFile([
      entry({ type: "session", version: 1, id: "sess-empty", cwd: "D:\\empty", createdAt: "2026-10-01T00:00:00.000Z" }),
    ]),
    "broken.jsonl": sessionFile([
      entry({ type: "oops", id: "not-a-session" }),
      message("x", null, "2026-01-01T00:00:00.000Z", "user", "this file has no valid header and must be skipped"),
    ]),
  };
}

// ---- 用例表：Node 录制与 Rust 测试共用的唯一来源 ----

const search = (name, query) => ({ name: `search.${name}`, method: "GET", path: "/sessions/search", query });

const cases = [
  { name: "health", method: "GET", path: "/global/health" },
  { name: "sessions", method: "GET", path: "/sessions" },
  search("parser", { q: "parser" }),
  search("chinese", { q: "增量解析" }),
  search("title", { q: "Parser planning" }),
  search("upper", { q: "NEEDLE" }),
  search("emoji", { q: "😀" }),
  search("no-hits", { q: "zzzz-not-there" }),
  search("blank", { q: "   " }),
  search("too-long", { q: "a".repeat(201) }),
  search("exactly-max", { q: "a".repeat(200) }),
  search("limit-one", { q: "needle", limit: "1" }),
  search("limit-junk", { q: "parser", limit: "abc" }),
  search("limit-huge", { q: "needle", limit: "999" }),
  search("limit-fraction", { q: "needle", limit: "0.9" }),
  search("workspace-hit", { q: "parser", workspace: "D:/alpha" }),
  search("workspace-case", { q: "增量", workspace: "d:\\BETA" }),
  search("workspace-miss", { q: "parser", workspace: "D:/nowhere" }),
  { name: "search.no-query", method: "GET", path: "/sessions/search" },
  // /session/messages：「当前会话」取自 state.json。switchTo 表示录制前先在 Node 里切到该会话；
  // Rust 侧测试会据此写出等价的 state.json。
  { name: "messages.none", method: "GET", path: "/session/messages" },
  { name: "messages.echo", method: "GET", path: "/session/messages", switchTo: "2026-11-06T10-00-00-000Z_D-echo.jsonl" },
  { name: "messages.alpha", method: "GET", path: "/session/messages", switchTo: "2026-11-01T08-00-00-000Z_D-alpha.jsonl" },
  { name: "messages.blank-session-id", method: "GET", path: "/session/messages", query: { sessionId: "  " }, switchTo: "2026-11-06T10-00-00-000Z_D-echo.jsonl" },
  // 带 sessionId 的查询要在 Node 的活跃 runtime 里找：Rust 旁路不接管这类请求，只录制不比对
  { name: "messages.by-session-id", method: "GET", path: "/session/messages", query: { sessionId: "sess-echo" }, switchTo: "2026-11-06T10-00-00-000Z_D-echo.jsonl", nodeOnly: true },
  { name: "unauthorized", method: "GET", path: "/global/health", auth: false },
  { name: "not-found", method: "GET", path: "/definitely/not/here" },
  { name: "wrong-method", method: "POST", path: "/sessions" },
];

// ---- write ----

async function writeFixtures() {
  await mkdir(sessionsSource, { recursive: true });
  for (const name of await readdir(sessionsSource)) {
    if (name.endsWith(".jsonl")) await rm(path.join(sessionsSource, name));
  }
  for (const [name, content] of Object.entries(syntheticSessions())) {
    await writeFile(path.join(sessionsSource, name), content, "utf8");
  }
  await writeFile(path.join(fixturesDir, "cases.json"), `${JSON.stringify(cases, null, 2)}\n`, "utf8");
  console.log(`wrote ${Object.keys(syntheticSessions()).length} sessions and ${cases.length} cases to meowcode-rs/fixtures`);
}

// ---- record ----

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
function buildEnv(home, sessionsDir, token) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    MEOWCODE_HOME_DIR: home,
    USERPROFILE: home,
    HOME: home,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: token,
    MEOWCODE_SESSIONS_DIR: sessionsDir,
    MEOWCODE_WORKTREES_DIR: path.join(home, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(home, "workspace"),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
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
    const timer = setTimeout(() => reject(new Error(`Agent server not ready in 20s\n${stderr}`)), 20_000);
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
  return { child, ready, exited };
}

/** 响应里的绝对路径只在本机有意义：会话目录前缀换成占位符再落盘。 */
function normalizePaths(value, sessionsDir) {
  if (typeof value === "string") {
    return value.startsWith(sessionsDir) ? SESSIONS_PLACEHOLDER + value.slice(sessionsDir.length) : value;
  }
  if (Array.isArray(value)) return value.map((item) => normalizePaths(item, sessionsDir));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, normalizePaths(item, sessionsDir)]));
  }
  return value;
}

function requestUrl(baseUrl, testCase) {
  const query = testCase.query ? `?${new URLSearchParams(testCase.query).toString()}` : "";
  return `${baseUrl}${testCase.path}${query}`;
}

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-contract-"));
    try {
      const sessionsDir = path.join(root, "sessions");
      await mkdir(sessionsDir);
      for (const name of await readdir(sessionsSource)) {
        if (name.endsWith(".jsonl")) await copyFile(path.join(sessionsSource, name), path.join(sessionsDir, name));
      }
      const server = startNodeServer(buildEnv(root, sessionsDir, TOKEN));
      const baseUrl = await server.ready;
      if (testCase.switchTo) {
        // 与桌面端一致：先激活会话，Node 会把它记进 state.json 并成为「当前会话」
        const switched = await fetch(`${baseUrl}/session/switch`, {
          method: "POST",
          headers: { authorization: `Bearer ${TOKEN}`, "content-type": "application/json" },
          body: JSON.stringify({ filePath: path.join(sessionsDir, testCase.switchTo) }),
        });
        if (switched.status !== 200) {
          throw new Error(`${testCase.name}: cannot switch to ${testCase.switchTo}: ${switched.status} ${await switched.text()}`);
        }
      }
      const response = await fetch(requestUrl(baseUrl, testCase), {
        method: testCase.method,
        headers: testCase.auth === false ? {} : { authorization: `Bearer ${TOKEN}` },
      });
      const text = await response.text();
      const body = normalizePaths(text ? JSON.parse(text) : null, sessionsDir);
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          body,
        }, null, 2)}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${cases.length} cases from the Node server to meowcode-rs/fixtures/node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-contract.mjs <write|record>");
  process.exitCode = 1;
}
