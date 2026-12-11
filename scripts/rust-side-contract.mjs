#!/usr/bin/env node
/**
 * 侧栏会话（`/side/session/*`）里 **只依赖磁盘 + `state.json`** 的三条路由的契约
 * fixtures（`meowcode-rs/fixtures/side/`）。
 *
 *   node scripts/rust-side-contract.mjs record   用真实 Node 服务端逐条跑，把状态码、
 *                                                `content-type` / `cache-control`、响应体原文
 *                                                与请求之后的 `sessions/side/**` + `state.json`
 *                                                写进 `cases.json`
 *
 * 覆盖：
 *   GET  /side/session                 当前侧会话投影（会话文件 + 独立指针）
 *   GET  /side/session/messages        消息 / 压缩点投影
 *   POST /side/session/recovered/discard  丢弃重启后未交付的排队消息（追加落盘）
 *
 * 其余 13 条 `/side/session/*` 都要 `sideRuntime` 的内存态（活跃回合、队列、审批、
 * provider 配置、上下文占用、压缩），见 `meowcode-rs/meow-server/src/routes_side.rs`
 * 顶部表格；它们没有进本契约，也没有进 `desktop/rust-sidecar.cjs` 的路由表。
 *
 * # 用例形状
 *
 * 每条用例一份全新的临时树。`seed` 是请求前的文件（相对临时根），`<root>` 是临时根
 * 占位符。`expect.bodyText` 是 `response.text()` 原文：比的是序列化后的字符串本身，
 * 键序是契约。`expect.tree` 是请求之后的 `sessions/side/**` 与 `state.json`。
 *
 * # 归一化（录制与 Rust 测试用同一套）
 *
 * - 临时根 → `<root>`（JSON 转义形态、正斜杠形态、原始形态都替换）；
 * - 路径分隔符：JSON 里的 `\\` 统一成正斜杠，fixture 在 Windows 录、别的平台回放也能比；
 * - `queued_prompt_removed` 的 `id` / `timestamp` 每次写都不同 → `<id>` / `<timestamp>`。
 *   只归一化这一类行，种子里的固定 id / 时间保持原样。
 */
import crypto from "node:crypto";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "side");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "side-contract-token";
const ROOT_PLACEHOLDER = "<root>";

// 录制时不要被宿主机上的随机 id 影响（会话文件 / 状态写入都不该带随机值；
// 真的带上时下面的占位符归一化会兜住）。
crypto.randomUUID = () => "00000000-0000-4000-8000-000000000000";
syncBuiltinESMExports();

const WORKSPACE = `${ROOT_PLACEHOLDER}/workspace`;
const BASE_ISO = "2026-01-01T00:00:00.000Z";
const SIDE_FILE = `${ROOT_PLACEHOLDER}/sessions/side/current.jsonl`;

function sessionFile(id, entries = [], cwd = WORKSPACE) {
  const lines = [JSON.stringify({ type: "session", version: 2, id, cwd, createdAt: BASE_ISO })];
  for (const entry of entries) lines.push(JSON.stringify(entry));
  return `${lines.join("\n")}\n`;
}

const stateJson = (fields) => JSON.stringify(fields);

const message = (id, parentId, role, content, extra = {}) => ({
  type: "message",
  id,
  parentId,
  timestamp: BASE_ISO,
  message: { role, content, ...extra },
});

const sideState = (file = SIDE_FILE) =>
  stateJson({
    version: 1,
    sideLastSessionFile: file,
    updatedAt: BASE_ISO,
  });

// ---------------------------------------------------------------------------
// 种子
// ---------------------------------------------------------------------------

const fullProjectionEntries = [
  { type: "session_settings", id: "s1", parentId: null, timestamp: BASE_ISO, approvalMode: "default", mode: "goal" },
  { type: "session_settings", id: "s2", parentId: "s1", timestamp: BASE_ISO, approvalMode: "read-only" },
  message("m1", "s2", "user", "hello"),
  { type: "turn_start", id: "t1", parentId: "m1", timestamp: BASE_ISO, turnId: "turn-1", queueId: "q2", text: "two" },
  { type: "turn_end", id: "t1e", parentId: "t1", timestamp: BASE_ISO, turnId: "turn-1", status: "error", error: "boom" },
  { type: "queued_prompt", id: "q1e", parentId: "t1e", timestamp: BASE_ISO, queueId: "q1", text: "one" },
  { type: "queued_prompt", id: "q2e", parentId: "q1e", timestamp: BASE_ISO, queueId: "q2", text: "two" },
  { type: "queued_prompt", id: "q3e", parentId: "q2e", timestamp: BASE_ISO, queueId: "q3", text: "three" },
  { type: "queued_prompt_removed", id: "q3r", parentId: "q3e", timestamp: BASE_ISO, queueId: "q3", reason: "user" },
  { type: "queued_prompt", id: "q4e", parentId: "q3r", timestamp: BASE_ISO, queueId: "q4", text: "four" },
];

const messageProjectionEntries = [
  message("m1", null, "user", "hello", { images: [{ data: "AAAA" }], documents: [] }),
  message("m2", "m1", "assistant", "hi", { images: [], documents: [] }),
  { type: "compaction_started", id: "c1s", parentId: "m2", timestamp: BASE_ISO, compactionId: "c1", messageIndex: 2 },
  { type: "compaction_summary", id: "c1m", parentId: "c1s", timestamp: BASE_ISO, compactionId: "c1", summary: "first" },
  { type: "compaction_end", id: "c1e", parentId: "c1m", timestamp: BASE_ISO, compactionId: "c1", status: "completed" },
  message("m3", "c1e", "user", "second"),
  { type: "compaction_summary", id: "n1", parentId: "m3", timestamp: BASE_ISO, summary: "native" },
  { type: "compaction_started", id: "c3s", parentId: "n1", timestamp: BASE_ISO, compactionId: "c3" },
  { type: "compaction_summary", id: "c3m", parentId: "c3s", timestamp: BASE_ISO, compactionId: "c3", summary: "" },
  { type: "compaction_end", id: "c3e", parentId: "c3m", timestamp: BASE_ISO, compactionId: "c3", status: "failed" },
];

const discardEntries = [
  { type: "queued_prompt", id: "q1e", parentId: null, timestamp: BASE_ISO, queueId: "q1", text: "one" },
  { type: "queued_prompt", id: "q2e", parentId: "q1e", timestamp: BASE_ISO, queueId: "q2", text: "two" },
];

const removedEntries = [
  { type: "queued_prompt", id: "q1e", parentId: null, timestamp: BASE_ISO, queueId: "q1", text: "one" },
  { type: "queued_prompt_removed", id: "q1r", parentId: "q1e", timestamp: BASE_ISO, queueId: "q1", reason: "discarded" },
];

const CASES = [
  {
    name: "session.no-side-session",
    request: { method: "GET", path: "/side/session" },
    seed: {},
  },
  {
    name: "session.full-projection",
    request: { method: "GET", path: "/side/session" },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-full", fullProjectionEntries),
    },
  },
  {
    name: "session.pointer-outside-side",
    request: { method: "GET", path: "/side/session" },
    seed: {
      "sessions/state.json": sideState(`${ROOT_PLACEHOLDER}/sessions/outside.jsonl`),
    },
  },
  {
    name: "session.pointer-nested",
    request: { method: "GET", path: "/side/session" },
    seed: {
      "sessions/state.json": sideState(`${ROOT_PLACEHOLDER}/sessions/side/sub/current.jsonl`),
      "sessions/side/sub/current.jsonl": sessionFile("nested"),
    },
  },
  {
    name: "session.approval-default-normalizes",
    request: { method: "GET", path: "/side/session" },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-approval", [
        { type: "session_settings", id: "s1", parentId: null, timestamp: BASE_ISO, approvalMode: "default", mode: "plan" },
      ]),
    },
  },
  {
    name: "session.provider-fallback",
    request: { method: "GET", path: "/side/session" },
    env: {
      MEOWCODE_PROVIDERS: JSON.stringify([
        { id: "p1", model: "m1", enabled: false },
        { id: "p2", model: "m2" },
        { id: "p3", model: "m3", enabled: true },
      ]),
      MEOWCODE_PROVIDER_ID: "p1",
    },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-provider", [
        { type: "queued_prompt", id: "q1e", parentId: null, timestamp: BASE_ISO, queueId: "q1", text: "one" },
      ]),
    },
  },
  {
    name: "messages.no-side-session",
    request: { method: "GET", path: "/side/session/messages" },
    seed: {},
  },
  {
    name: "messages.empty-session",
    request: { method: "GET", path: "/side/session/messages" },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-empty", []),
    },
  },
  {
    name: "messages.assets-and-compactions",
    request: { method: "GET", path: "/side/session/messages" },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-messages", messageProjectionEntries),
    },
  },
  {
    name: "messages.pointer-outside-side",
    request: { method: "GET", path: "/side/session/messages" },
    seed: {
      "sessions/state.json": sideState(`${ROOT_PLACEHOLDER}/sessions/outside.jsonl`),
    },
  },
  {
    name: "discard.missing-id",
    request: { method: "POST", path: "/side/session/recovered/discard", body: {} },
    seed: {},
  },
  {
    name: "discard.empty-body",
    request: { method: "POST", path: "/side/session/recovered/discard" },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-empty-body", discardEntries),
    },
  },
  {
    name: "discard.no-session",
    request: { method: "POST", path: "/side/session/recovered/discard", body: { id: "q1" } },
    seed: {},
  },
  {
    name: "discard.success",
    request: { method: "POST", path: "/side/session/recovered/discard", body: { id: "q1" } },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-discard", discardEntries),
    },
  },
  {
    name: "discard.unknown",
    request: { method: "POST", path: "/side/session/recovered/discard", body: { id: "nope" } },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-unknown", discardEntries),
    },
  },
  {
    name: "discard.already-removed",
    request: { method: "POST", path: "/side/session/recovered/discard", body: { id: "q1" } },
    seed: {
      "sessions/state.json": sideState(),
      "sessions/side/current.jsonl": sessionFile("side-removed", removedEntries),
    },
  },
];

// ---------------------------------------------------------------------------
// 临时树 / 归一化
// ---------------------------------------------------------------------------

function materialize(text, root) {
  return String(text).replaceAll(ROOT_PLACEHOLDER, root.replaceAll("\\", "/"));
}

function normalizeText(text, root) {
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  let out = String(text);
  out = out.split(jsonRoot).join(ROOT_PLACEHOLDER);
  out = out.split(root.replaceAll("\\", "/")).join(ROOT_PLACEHOLDER);
  out = out.split(root).join(ROOT_PLACEHOLDER);
  // 路径分隔符统一成 `/`；只处理 JSON 里的 `\\` 对，`\n` 之类的转义保持原样。
  out = out.split("\\\\").join("/");
  return out;
}

function normalizeRemovalLine(line) {
  if (!line.includes('"type":"queued_prompt_removed"')) return line;
  return line
    .replace(/"id":"[^"]*"/, '"id":"<id>"')
    .replace(/"timestamp":"[^"]*"/, '"timestamp":"<timestamp>"');
}

function normalizeTreeText(text, root) {
  return normalizeText(text, root)
    .split("\n")
    .map(normalizeRemovalLine)
    .join("\n");
}

async function walk(dir, prefix, out) {
  let entries;
  try {
    entries = await readdir(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const entry of entries) {
    const relative = `${prefix}/${entry.name}`;
    const absolute = path.join(dir, entry.name);
    if (entry.isDirectory()) await walk(absolute, relative, out);
    else out[relative] = await readFile(absolute, "utf8");
  }
}

async function readTree(root) {
  const out = {};
  try {
    out["sessions/state.json"] = await readFile(path.join(root, "sessions", "state.json"), "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
  await walk(path.join(root, "sessions", "side"), "sessions/side", out);
  return Object.fromEntries(
    Object.entries(out)
      .sort(([left], [right]) => left.localeCompare(right))
      .map(([key, value]) => [key, normalizeTreeText(value, root)]),
  );
}

// ---------------------------------------------------------------------------
// 起服务端 / 录制
// ---------------------------------------------------------------------------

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

function applyEnv(env) {
  for (const key of Object.keys(process.env)) {
    if (key.startsWith("MEOWCODE_")) delete process.env[key];
  }
  Object.assign(process.env, env);
}

async function request(baseUrl, testCase) {
  const init = {
    method: testCase.request.method,
    headers: { authorization: `Bearer ${TOKEN}` },
  };
  if (testCase.request.body !== undefined) {
    init.headers["content-type"] = "application/json";
    init.body = JSON.stringify(testCase.request.body);
  }
  const response = await fetch(`${baseUrl}${testCase.request.path}`, init);
  const text = await response.text();
  return {
    status: response.status,
    contentType: response.headers.get("content-type"),
    cacheControl: response.headers.get("cache-control"),
    bodyText: text,
  };
}

async function recordCase(testCase, startServer) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-side-contract-"));
  try {
    for (const [relative, content] of Object.entries(testCase.seed)) {
      const target = path.join(root, relative);
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, materialize(content, root), "utf8");
    }
    await mkdir(path.join(root, "workspace"), { recursive: true });

    const env = buildEnv(root);
    Object.assign(env, testCase.env ?? {});
    applyEnv(env);

    const server = await startServer({ port: 0, token: TOKEN });
    const baseUrl = `http://127.0.0.1:${server.address().port}`;
    try {
      const observation = await request(baseUrl, testCase);
      const bodyText = normalizeText(observation.bodyText, root);
      if (bodyText.includes(root) || bodyText.includes(JSON.stringify(root).slice(1, -1))) {
        throw new Error(`${testCase.name}: the response leaks the temporary root`);
      }
      return {
        status: observation.status,
        contentType: observation.contentType,
        cacheControl: observation.cacheControl,
        bodyText,
        tree: await readTree(root),
      };
    } finally {
      await server.shutdown("test");
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function record() {
  const { startServer } = await import(pathToFileURL(serverScript).href);
  const recorded = [];
  for (const testCase of CASES) {
    recorded.push({ ...testCase, expect: await recordCase(testCase, startServer) });
    console.log(`recorded ${testCase.name}`);
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases: recorded }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} side cases to ${path
      .relative(repoRoot, casesPath)
      .split(path.sep)
      .join("/")}`,
  );
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-side-contract.mjs record");
  process.exitCode = 1;
}
