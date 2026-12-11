#!/usr/bin/env node
/**
 * 会话写路由第二批的契约 fixtures（`meowcode-rs/fixtures/session-write/`）：
 *
 *   POST /session/new            （`src/server/server.ts:2968`）
 *   POST /session/switch         （`:3063`）
 *   PUT  /sessions/title         （`:2083`）
 *   POST /session/export         （`:2760`）
 *   POST /session/answer         （`:3364`）
 *   POST /session/queue/remove   （`:3214`）
 *   POST /session/queue/reorder  （`:3238`）
 *   POST /session/queue/edit     （`:3274`）
 *
 *   node scripts/rust-session-write-contract.mjs record [name…]   用真实 Node 服务端逐个跑用例，
 *                                                                 把响应体（原始字节）与
 *                                                                 **请求之后的文件树**写进 `cases.json`
 *
 * 每条用例都是「全新进程 + 全新临时树」：建会话 / 改名 / 切会话都会写盘，复用会让顺序进结果。
 *
 * # 只归一化真正随机的量
 *
 * - `<root>`：临时根目录（响应里出现绝对路径时两边各自换回占位符）；会话文件名里还有一份
 *   `sessionFileName` 净化过的根目录（`D--Users-…-workspace`），也换回 `<root>`；
 * - `<timestamp>`：`new Date().toISOString()` 的值。Rust 侧没有可注入的时钟（路由用系统时钟），
 *   所以文件头 `createdAt`、标题条目的 `timestamp`、`state.json` 的 `updatedAt`、导出的
 *   `exportedAt` 都按占位符比；
 * - `<stamp>`：会话文件名前缀的时间戳（`toISOString()` 把 `:`/`.` 换成 `-`）；
 * - `<uuid>` / `<entry-id>`：`randomUUID()` 与 `newEntryId()`。
 *
 * 其余字节（键序、缩进、换行、错误文案）原样钉住。
 *
 * # 与 Node 的运行时状态
 *
 * Node 的 queue / ask 是内存态，这边的用例只能录「队列为空 / 没有挂起提问」这一半：
 * `queue/*` 全是 404 `not_queued`，`/session/answer` 一律 `handled:false`。成功分支在 Rust 里
 * 还没有等价实现（见 `routes_session_write.rs` 的模块文档）。
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "session-write");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "session-write-contract-token";
const ROOT_PLACEHOLDER = "<root>";

// ---------------------------------------------------------------------------
// 会话文件
// ---------------------------------------------------------------------------

const HEADER = (id, cwd, createdAt = "2026-01-02T03:04:05.000Z") =>
  JSON.stringify({ type: "session", version: 2, id, cwd, createdAt });
const entry = (value) => JSON.stringify(value);
const jsonl = (lines) => `${lines.join("\n")}\n`;

/** 一条内容完整的会话：用户/助手/工具/审批/用量/检查点/压缩/游离条目都有。 */
function richSession(cwd) {
  const at = (seconds) =>
    `2026-01-02T03:${String(4 + seconds).padStart(2, "0")}:00.000Z`;
  return jsonl([
    HEADER("sess-export", cwd),
    entry({ type: "title", id: "title1", parentId: null, timestamp: at(1), title: "导出用的会话" }),
    entry({
      type: "turn_start",
      id: "t1",
      parentId: "title1",
      timestamp: at(2),
      turnId: "turn-1",
      providerId: "deepseek",
      model: "deepseek-chat",
    }),
    entry({
      type: "message",
      id: "m1",
      parentId: "t1",
      timestamp: at(3),
      message: {
        role: "user",
        content: "先看 a.txt\n<details>用户正文里的标签</details>\n```js\nconst a = 1;",
      },
      imageRefs: [{ file: "sess-export/m1-0.png", mimeType: "image/png" }],
      documentRefs: [{ file: "sess-export/m1-1.pdf", mimeType: "application/pdf", name: "说明.pdf" }],
    }),
    entry({
      type: "message",
      id: "m2",
      parentId: "m1",
      timestamp: at(4),
      message: {
        role: "assistant",
        content: "读一下文件。",
        reasoning: "先确认文件存在",
        tool_calls: [
          {
            id: "call-1",
            type: "function",
            function: { name: "read_file", arguments: '{"path":"a.txt"}' },
          },
          {
            id: "call-2",
            type: "function",
            function: { name: "run_command", arguments: "not json" },
          },
        ],
      },
    }),
    entry({
      type: "message",
      id: "m3",
      parentId: "m2",
      timestamp: at(5),
      message: { role: "tool", tool_call_id: "call-1", name: "read_file", content: "file body" },
    }),
    entry({
      type: "approval",
      id: "a1",
      parentId: "m3",
      timestamp: at(6),
      callId: "call-2",
      tool: "run_command",
      approved: false,
      reason: "不许跑",
    }),
    entry({
      type: "message",
      id: "m3b",
      parentId: "a1",
      timestamp: at(6),
      message: { role: "tool", tool_call_id: "call-2", name: "run_command", content: "denied" },
    }),
    entry({
      type: "usage",
      id: "u1",
      parentId: "m3b",
      timestamp: at(7),
      inputTokens: 10,
      outputTokens: 20,
      cacheReadTokens: 3,
      cacheWriteTokens: 4,
    }),
    entry({
      type: "checkpoint",
      id: "c1",
      parentId: "u1",
      timestamp: at(8),
      label: "改文件前",
      auto: true,
      fileChanges: ["a.txt", "b.txt"],
    }),
    entry({
      type: "compaction_summary",
      id: "cs1",
      parentId: "c1",
      timestamp: at(9),
      summary: "旧摘要",
    }),
    entry({
      type: "compaction_end",
      id: "ce1",
      parentId: "cs1",
      timestamp: at(10),
      status: "completed",
    }),
    entry({
      type: "message",
      id: "m4",
      parentId: "ce1",
      timestamp: at(11),
      message: { role: "assistant", content: "第一轮结束" },
    }),
    entry({
      type: "turn_end",
      id: "te1",
      parentId: "m4",
      timestamp: at(12),
      turnId: "turn-1",
      status: "aborted",
      error: "boom",
    }),
    entry({
      type: "message",
      id: "loose1",
      parentId: "te1",
      timestamp: at(13),
      message: { role: "assistant", content: "游离的一条" },
    }),
  ]);
}

/** 同一棵树里两条简单会话：切会话只关心 header + message 投影。 */
function simpleSession(cwd, id, text) {
  return jsonl([
    HEADER(id, cwd),
    entry({
      type: "message",
      id: `${id}-m1`,
      parentId: null,
      timestamp: "2026-01-02T04:00:00.000Z",
      message: { role: "user", content: text },
    }),
    entry({
      type: "message",
      id: `${id}-m2`,
      parentId: `${id}-m1`,
      timestamp: "2026-01-02T04:01:00.000Z",
      message: { role: "assistant", content: `答 ${text}` },
    }),
  ]);
}

/** Node 启动恢复会话时会重写 state.json（反斜杠、无结尾换行）；种子照同一形状写。 */
const state = (name) =>
  JSON.stringify({
    version: 1,
    lastSessionFile: `<root>\\sessions\\${name}`,
    updatedAt: "2026-01-02T00:00:00.000Z",
  });

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

const cases = [
  // ---- POST /session/switch ----
  {
    name: "switch.valid",
    method: "POST",
    path: "/session/switch",
    body: { filePath: "<root>/sessions/b.jsonl" },
    tree: {
      "sessions/a.jsonl": simpleSession("<root>/workspace", "sess-a", "旧会话"),
      "sessions/b.jsonl": simpleSession("<root>/workspace", "sess-b", "新会话"),
      "sessions/state.json": state("a.jsonl"),
    },
  },
  {
    name: "switch.file-path-outside-sessions",
    method: "POST",
    path: "/session/switch",
    body: { filePath: "<root>/workspace/x.jsonl" },
    tree: { "workspace/x.jsonl": simpleSession("<root>/workspace", "sess-x", "x") },
  },
  {
    name: "switch.nested-file-path",
    method: "POST",
    path: "/session/switch",
    body: { filePath: "<root>/sessions/sub/b.jsonl" },
    tree: { "sessions/sub/b.jsonl": simpleSession("<root>/workspace", "sess-b", "b") },
  },
  {
    name: "switch.missing-file",
    method: "POST",
    path: "/session/switch",
    body: { filePath: "<root>/sessions/nope.jsonl" },
    tree: {},
  },
  {
    name: "switch.invalid-session-file",
    method: "POST",
    path: "/session/switch",
    body: { filePath: "<root>/sessions/bad.jsonl" },
    tree: { "sessions/bad.jsonl": '{"type":"message","id":"x"}\n' },
  },
  {
    name: "switch.empty-file-path",
    method: "POST",
    path: "/session/switch",
    body: { filePath: "   " },
    tree: {},
  },

  // ---- PUT /sessions/title ----
  {
    name: "sessions-title.rename",
    method: "PUT",
    path: "/sessions/title",
    body: { filePath: "<root>/sessions/a.jsonl", title: "  新标题  " },
    tree: {
      "sessions/a.jsonl": simpleSession("<root>/workspace", "sess-a", "旧会话"),
      "sessions/state.json": state("a.jsonl"),
    },
  },
  {
    name: "sessions-title.clips-at-100",
    method: "PUT",
    path: "/sessions/title",
    body: { filePath: "<root>/sessions/a.jsonl", title: "字".repeat(150) },
    tree: {
      "sessions/a.jsonl": simpleSession("<root>/workspace", "sess-a", "旧会话"),
      "sessions/state.json": state("a.jsonl"),
    },
  },
  {
    name: "sessions-title.empty-title",
    method: "PUT",
    path: "/sessions/title",
    body: { filePath: "<root>/sessions/a.jsonl", title: "   " },
    tree: {
      "sessions/a.jsonl": simpleSession("<root>/workspace", "sess-a", "旧会话"),
      "sessions/state.json": state("a.jsonl"),
    },
  },
  {
    name: "sessions-title.bad-file-path",
    method: "PUT",
    path: "/sessions/title",
    body: { filePath: "<root>/workspace/a.jsonl", title: "x" },
    tree: {},
  },
  {
    name: "sessions-title.missing-file",
    method: "PUT",
    path: "/sessions/title",
    body: { filePath: "<root>/sessions/nope.jsonl", title: "x" },
    tree: {},
  },

  // ---- POST /session/new ----
  {
    name: "session-new.explicit-cwd",
    method: "POST",
    path: "/session/new",
    body: { cwd: "<root>/workspace" },
    tree: {},
  },
  {
    name: "session-new.defaults-to-workspace",
    method: "POST",
    path: "/session/new",
    body: {},
    tree: {},
  },
  {
    name: "session-new.approval-mode",
    method: "POST",
    path: "/session/new",
    body: { cwd: "<root>/workspace", approvalMode: "read-only" },
    tree: {},
  },
  {
    name: "session-new.approval-mode-default",
    method: "POST",
    path: "/session/new",
    body: { cwd: "<root>/workspace", approvalMode: "default" },
    tree: {},
  },
  {
    name: "session-new.bad-approval-mode",
    method: "POST",
    path: "/session/new",
    body: { cwd: "<root>/workspace", approvalMode: "yolo" },
    tree: {},
  },

  // ---- POST /session/export ----
  {
    name: "export.json",
    method: "POST",
    path: "/session/export",
    body: { filePath: "<root>/sessions/rich.jsonl", format: "json" },
    tree: {
      "sessions/rich.jsonl": richSession("<root>/workspace"),
      "sessions/state.json": state("rich.jsonl"),
    },
  },
  {
    name: "export.markdown",
    method: "POST",
    path: "/session/export",
    body: { filePath: "<root>/sessions/rich.jsonl", format: "markdown" },
    tree: {
      "sessions/rich.jsonl": richSession("<root>/workspace"),
      "sessions/state.json": state("rich.jsonl"),
    },
  },
  {
    name: "export.markdown-no-thinking-no-tools-clipped",
    method: "POST",
    path: "/session/export",
    body: {
      filePath: "<root>/sessions/rich.jsonl",
      format: "markdown",
      includeThinking: false,
      includeTools: false,
      inlineImages: false,
      maxToolOutput: 5,
    },
    tree: {
      "sessions/rich.jsonl": richSession("<root>/workspace"),
      "sessions/state.json": state("rich.jsonl"),
    },
  },
  {
    name: "export.html",
    method: "POST",
    path: "/session/export",
    body: { filePath: "<root>/sessions/rich.jsonl", format: "html" },
    tree: {
      "sessions/rich.jsonl": richSession("<root>/workspace"),
      "sessions/state.json": state("rich.jsonl"),
    },
  },
  {
    name: "export.defaults-to-markdown",
    method: "POST",
    path: "/session/export",
    body: { filePath: "<root>/sessions/rich.jsonl" },
    tree: {
      "sessions/rich.jsonl": richSession("<root>/workspace"),
      "sessions/state.json": state("rich.jsonl"),
    },
  },
  {
    name: "export.missing-file",
    method: "POST",
    path: "/session/export",
    body: { filePath: "<root>/sessions/nope.jsonl", format: "json" },
    tree: {},
  },
  {
    name: "export.bad-file-path",
    method: "POST",
    path: "/session/export",
    body: { filePath: "<root>/workspace/rich.jsonl", format: "json" },
    tree: {},
  },

  // ---- POST /session/answer ----
  {
    name: "answer.no-pending-ask",
    method: "POST",
    path: "/session/answer",
    body: { callId: "call-1", answers: ["甲", "乙"] },
    tree: {},
  },
  {
    name: "answer.single-answer",
    method: "POST",
    path: "/session/answer",
    body: { callId: "call-1", answer: "甲" },
    tree: {},
  },
  {
    name: "answer.missing-call-id",
    method: "POST",
    path: "/session/answer",
    body: { answers: [] },
    tree: {},
  },

  // ---- queue/* ----
  {
    name: "queue-remove.blank-id",
    method: "POST",
    path: "/session/queue/remove",
    body: { id: "  " },
    tree: {},
  },
  {
    name: "queue-remove.unknown-id",
    method: "POST",
    path: "/session/queue/remove",
    body: { id: "q1" },
    tree: {},
  },
  {
    name: "queue-remove.unknown-session",
    method: "POST",
    path: "/session/queue/remove",
    body: { id: "q1", sessionId: "ghost" },
    tree: {},
  },
  {
    name: "queue-reorder.bad-before-id",
    method: "POST",
    path: "/session/queue/reorder",
    body: { id: "q1", beforeId: 5 },
    tree: {},
  },
  {
    name: "queue-reorder.unknown-id",
    method: "POST",
    path: "/session/queue/reorder",
    body: { id: "q1", beforeId: null },
    tree: {},
  },
  {
    name: "queue-edit.blank-message",
    method: "POST",
    path: "/session/queue/edit",
    body: { id: "q1", message: "  " },
    tree: {},
  },
  {
    name: "queue-edit.unknown-id",
    method: "POST",
    path: "/session/queue/edit",
    body: { id: "q1", message: "改一下" },
    tree: {},
  },
];

// ---------------------------------------------------------------------------
// 录制
// ---------------------------------------------------------------------------

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
function buildEnv(root) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    MEOWCODE_HOME_DIR: root,
    USERPROFILE: root,
    HOME: root,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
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

const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(root);

function substituteDeep(value, root) {
  if (typeof value === "string") return substitute(value, root);
  if (Array.isArray(value)) return value.map((item) => substituteDeep(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, substituteDeep(item, root)]),
    );
  }
  return value;
}

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    // 树里的占位符都落在 JSON 字符串里：替换成转义过的根，否则 Windows 反斜杠会破坏 JSON
    await writeFile(target, content.split(ROOT_PLACEHOLDER).join(JSON.stringify(root).slice(1, -1)), "utf8");
  }
}

/** `sessionFileName` 里 cwd 的净化规则（会话文件名带着临时目录名）。 */
function sanitizeCwd(cwd) {
  const stripped = /^([a-zA-Z]):\\?/.test(cwd) ? cwd.replace(/^([a-zA-Z]):\\?/, "$1-") : cwd;
  return stripped
    .replace(/[<>:"/\\|?*\s]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

/** 只看会话目录：`.jsonl` / `state.json` / `index.json` 与 assets。 */
async function readTree(root) {
  const out = {};
  const sessionsDir = path.join(root, "sessions");
  const walk = async (dir, prefix) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const item of entries) {
      const relative = `${prefix}/${item.name}`;
      const full = path.join(dir, item.name);
      if (item.isDirectory()) {
        await walk(full, relative);
        continue;
      }
      // index.json 的键序取决于 Promise.all 的完成顺序，且它是关闭会话时的副产品
      if (item.name === "index.json") continue;
      out[relative] = await readFile(full, "utf8").catch(() => "<binary>");
    }
  };
  await walk(sessionsDir, "sessions");
  return out;
}

const ISO_TIMESTAMP = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g;
const FILE_STAMP = /\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z/g;
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;

/** 把真正随机的量换成占位符；其余字节原样保留。 */
function normalize(text, root) {
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  let out = text.split(jsonRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  out = out.split(sanitizeCwd(root)).join(ROOT_PLACEHOLDER);
  out = out.replace(FILE_STAMP, "<stamp>");
  out = out.replace(ISO_TIMESTAMP, "<timestamp>");
  out = out.replace(UUID, "<uuid>");
  out = out.replace(/"id":"[0-9a-f]{16}"/g, '"id":"<entry-id>"');
  out = out.replace(/"parentId":"[0-9a-f]{16}"/g, '"parentId":"<entry-id>"');
  return out;
}

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-session-write-"));
  try {
    await mkdir(path.join(root, "sessions"), { recursive: true });
    await mkdir(path.join(root, "workspace"), { recursive: true });
    await materialize(root, testCase.tree);

    const server = startNodeServer(buildEnv(root));
    try {
      const baseUrl = await server.ready;
      const init = {
        method: testCase.method,
        headers: { authorization: `Bearer ${TOKEN}` },
      };
      if (testCase.body !== undefined) {
        init.headers["content-type"] = "application/json";
        init.body = JSON.stringify(substituteDeep(testCase.body, root));
      }
      const response = await fetch(`${baseUrl}${testCase.path}`, init);
      const bodyText = normalize(await response.text(), root);
      if (bodyText.includes(root) || bodyText.includes(JSON.stringify(root).slice(1, -1))) {
        throw new Error(`${testCase.name}: the response leaks the temporary root`);
      }
      const rawTree = await readTree(root);
      const tree = {};
      for (const [key, value] of Object.entries(rawTree)) {
        tree[normalize(key, root)] = normalize(value, root);
      }
      return {
        status: response.status,
        contentType: response.headers.get("content-type"),
        cacheControl: response.headers.get("cache-control"),
        bodyText,
        tree,
      };
    } finally {
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function record(only) {
  const table = JSON.parse(await readFile(casesPath, "utf8").catch(() => "null")) ?? {
    token: TOKEN,
    rootPlaceholder: ROOT_PLACEHOLDER,
    cases: [],
  };
  const recordedByName = new Map(table.cases.map((item) => [item.name, item]));
  const selected = only.length
    ? cases.filter((item) => only.includes(item.name))
    : cases;
  for (const testCase of selected) {
    const expect = await recordCase(testCase);
    recordedByName.set(testCase.name, { ...testCase, expect });
    console.log(`recorded ${testCase.name}`);
  }
  const ordered = cases.map((item) => recordedByName.get(item.name)).filter(Boolean);
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify(
      { token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases: ordered },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${selected.length} session-write cases to meowcode-rs/fixtures/session-write/cases.json`,
  );
}

const command = process.argv[2];
if (command === "record") {
  await record(process.argv.slice(3));
} else {
  console.error("usage: node scripts/rust-session-write-contract.mjs record [name…]");
  process.exitCode = 1;
}
