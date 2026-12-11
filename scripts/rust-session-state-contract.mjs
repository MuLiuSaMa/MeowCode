#!/usr/bin/env node
/**
 * `state.json`（最后活动会话指针）的契约 fixtures（`meowcode-rs/fixtures/session-state/`）。
 *
 *   node scripts/rust-session-state-contract.mjs write     生成用例表 `cases.json`
 *   node scripts/rust-session-state-contract.mjs record    用真实 Node 服务端逐条跑，把每一步
 *                                                          之后的 `state.json` 原始字节录到
 *                                                          `node/<name>.json`
 *   node scripts/rust-session-state-contract.mjs record switch   只录名字包含 `switch` 的用例
 *
 * # 为什么驱动整个服务端
 *
 * `readSessionState` / `updateSessionState` / `rememberActiveSession` 是
 * `src/server/server.ts` 里 `startServer()` 的闭包，没有导出。用例只能从外部观察：
 * 启动一次服务端 = 一次 `readSessionState()` + `runtime.restore()` + 启动写；每条会话路由
 * = 一次 `updateSessionState()`。录制脚本把每次写拆成用例表里的原子操作
 * （`remember` / `sideLast` / `clearSide`），Rust 用同一串操作回放并逐字节比 `state.json`。
 *
 * # 确定性
 *
 * - `globalThis.Date` 的无参构造钉死成 2026-01-01T00:00:00.000Z（`Date.now()` 仍是真实
 *   时间，服务端的超时/退避不受影响），所以 `updatedAt`、会话文件名、`createdAt` 都不随
 *   运行时间漂移；`updatedAt` 因此可以直接写进 fixture，不需要占位符。
 * - `crypto.randomUUID` 换成计数器，服务端写出来的会话 id 固定。
 * - 服务端在同一个进程里只 import 一次（冷启动 ~40s 是模块编译，之后每条约 1s）。
 *
 * # 归一化
 *
 * 只有临时目录：`<root>` 是每条用例专属临时目录的占位符；`/side/session/new` 生成的文件名
 * 里嵌着被 sanitize 过的 cwd，统一换成 `<workspace>`；反斜杠换成正斜杠。其余字节原样比对。
 */
import crypto from "node:crypto";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "session-state");
const nodeDir = path.join(fixturesDir, "node");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const ROOT_PLACEHOLDER = "<root>";
const WORKSPACE_PLACEHOLDER = "<workspace>";
const TOKEN = "session-state-contract-token";
const BASE_ISO = "2026-01-01T00:00:00.000Z";

// ---- 确定性 Date / UUID（必须在 import 服务端之前打好补丁）----

const RealDate = Date;
class FixedDate extends RealDate {
  constructor(...args) {
    if (args.length === 0) super(RealDate.parse(BASE_ISO));
    else super(...args);
  }

  static now() {
    return RealDate.now();
  }
}
globalThis.Date = FixedDate;

let uuidCounter = 0;
crypto.randomUUID = () => {
  const head = String(uuidCounter++).padStart(8, "0");
  return `${head}-0000-4000-8000-000000000000`;
};
syncBuiltinESMExports();

// ---- 造会话文件 ----

/** 会话头 + 若干消息条目；`updatedAt` 由最后一条消息的 timestamp 决定。 */
function sessionFile({ id, cwd, createdAt = BASE_ISO, messages = [] }) {
  const lines = [JSON.stringify({ type: "session", version: 2, id, cwd, createdAt })];
  for (const [index, item] of messages.entries()) {
    lines.push(
      JSON.stringify({
        type: "message",
        id: `${id}-m${index}`,
        timestamp: item.timestamp,
        message: {
          role: item.role ?? "user",
          content: [{ type: "text", text: item.text }],
        },
      }),
    );
  }
  return `${lines.join("\n")}\n`;
}

const stateJson = (fields) => JSON.stringify(fields);

const WORKSPACE = `${ROOT_PLACEHOLDER}/workspace`;
const OTHER_WORKSPACE = `${ROOT_PLACEHOLDER}/other-workspace`;

const staleState = (last) =>
  stateJson({
    version: 1,
    lastSessionFile: last,
    updatedAt: "1999-01-01T00:00:00.000Z",
  });

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const CASES = [
  // 首次启动：没有 state.json，也没有会话 → 什么都不写
  {
    name: "read.first-launch-no-file",
    seed: {},
    workspace: "workspace",
    steps: [{ get: "/session" }, { get: "/side/session" }],
  },
  // 首次启动后的第一次写：side 先落盘，键序是 version, sideLastSessionFile, updatedAt
  {
    name: "write.first-launch-side",
    seed: {},
    workspace: "workspace",
    steps: [{ post: "/side/session/new", body: { cwd: WORKSPACE } }],
  },
  // 坏 JSON：readSessionState 回落 {version:1}，再按「工作区最新会话」恢复并写盘
  {
    name: "read.corrupt-json-falls-back-to-latest",
    seed: {
      "sessions/state.json": '{"version":1,"lastSessionFile":',
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
      "sessions/b.jsonl": sessionFile({
        id: "b",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:02.000Z",
        messages: [{ timestamp: "2026-01-01T00:00:03.000Z", text: "newer" }],
      }),
    },
    workspace: "workspace",
    steps: [{ get: "/session" }],
  },
  // 正常读：lastSessionFile 指哪切哪（哪怕不是最新），sideLastSessionFile 一并保留
  {
    name: "read.keeps-last-and-side",
    seed: {
      "sessions/state.json": stateJson({
        version: 1,
        lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/a.jsonl`,
        sideLastSessionFile: `${ROOT_PLACEHOLDER}/sessions/side/old.jsonl`,
        updatedAt: "1999-01-01T00:00:00.000Z",
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
      "sessions/b.jsonl": sessionFile({
        id: "b",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:02.000Z",
        messages: [{ timestamp: "2026-01-01T00:00:03.000Z", text: "newer" }],
      }),
      "sessions/side/old.jsonl": sessionFile({
        id: "side-old",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
    },
    workspace: "workspace",
    steps: [
      { get: "/session" },
      { get: "/side/session" },
      { post: "/session/switch", body: { filePath: `${ROOT_PLACEHOLDER}/sessions/b.jsonl` } },
      { get: "/session" },
    ],
  },
  // 字段类型不对 / 多出来的键：读时全部丢掉，version 强制回 1
  {
    name: "read.drops-non-string-fields",
    seed: {
      "sessions/state.json": stateJson({
        version: 7,
        lastSessionFile: 123,
        sideLastSessionFile: false,
        updatedAt: "1999-01-01T00:00:00.000Z",
        extra: { nested: true },
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
    },
    workspace: "workspace",
    steps: [{ get: "/session" }, { get: "/side/session" }],
  },
  // 侧会话文件被删：restoreSideRuntime 失败后清掉 sideLastSessionFile，lastSessionFile 保留
  {
    name: "read.side-pointer-missing-clears",
    seed: {
      "sessions/state.json": stateJson({
        version: 1,
        lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/a.jsonl`,
        sideLastSessionFile: `${ROOT_PLACEHOLDER}/sessions/side/gone.jsonl`,
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
    },
    workspace: "workspace",
    steps: [{ get: "/session" }, { get: "/side/session" }],
  },
  // 工作区回落：指针指向的文件没了 → 取该工作区最新会话（不是全局最新）
  {
    name: "write.workspace-fallback",
    seed: {
      "sessions/state.json": stateJson({
        version: 1,
        lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/gone.jsonl`,
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
      "sessions/c.jsonl": sessionFile({
        id: "c",
        cwd: OTHER_WORKSPACE,
        createdAt: "2026-01-01T00:00:02.000Z",
        messages: [{ timestamp: "2026-01-01T00:00:03.000Z", text: "other workspace" }],
      }),
    },
    workspace: "workspace",
    steps: [{ get: "/session" }],
  },
  // 工作区切换：切到另一个 cwd 的会话，state.json 跟着换指针
  {
    name: "write.switch-across-workspaces",
    seed: {
      "sessions/state.json": stateJson({
        version: 1,
        lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/a.jsonl`,
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
      "sessions/b.jsonl": sessionFile({
        id: "b",
        cwd: OTHER_WORKSPACE,
        createdAt: "2026-01-01T00:00:02.000Z",
      }),
    },
    workspace: "workspace",
    steps: [
      { get: "/session" },
      { post: "/session/switch", body: { filePath: `${ROOT_PLACEHOLDER}/sessions/b.jsonl` } },
      { get: "/session" },
    ],
  },
  // 读时重建对象：文件里的键序/额外字段/version 都不保留，启动写回到 version, last, side
  {
    name: "read.canonicalizes-key-order",
    seed: {
      "sessions/state.json": stateJson({
        sideLastSessionFile: `${ROOT_PLACEHOLDER}/sessions/side/old.jsonl`,
        extra: true,
        lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/a.jsonl`,
        version: 3,
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
      "sessions/side/old.jsonl": sessionFile({
        id: "side-old",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
    },
    workspace: "workspace",
    steps: [{ get: "/session" }, { get: "/side/session" }],
  },
  // 键序：side 先于主会话写入时，后写的 lastSessionFile 追加在 updatedAt 之后
  {
    name: "write.key-order-side-before-main",
    seed: {},
    workspace: "workspace",
    steps: [
      { post: "/side/session/new", body: { cwd: WORKSPACE } },
      { post: "/session/new", body: { cwd: WORKSPACE } },
      { get: "/session" },
    ],
  },
  // 并发两次写：一个动 lastSessionFile、一个动 sideLastSessionFile；两个键都必须在，
  // 且不因为读改写竞争丢掉任何一个（串行链）
  {
    name: "write.concurrent-two-fields",
    seed: {
      "sessions/state.json": stateJson({
        version: 1,
        lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/a.jsonl`,
        sideLastSessionFile: `${ROOT_PLACEHOLDER}/sessions/side/old.jsonl`,
      }),
      "sessions/a.jsonl": sessionFile({
        id: "a",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
      "sessions/b.jsonl": sessionFile({
        id: "b",
        cwd: OTHER_WORKSPACE,
        createdAt: "2026-01-01T00:00:02.000Z",
      }),
      "sessions/side/old.jsonl": sessionFile({
        id: "side-old",
        cwd: WORKSPACE,
        createdAt: "2026-01-01T00:00:01.000Z",
      }),
    },
    workspace: "workspace",
    steps: [
      {
        concurrent: [
          { post: "/session/switch", body: { filePath: `${ROOT_PLACEHOLDER}/sessions/b.jsonl` } },
          { post: "/side/session/new", body: { cwd: WORKSPACE } },
        ],
      },
    ],
  },
];

// ---------------------------------------------------------------------------
// 路径归一化
// ---------------------------------------------------------------------------

/** `src/agent/session-store.ts` 的 `sessionFileName()` 里那段 sanitize。 */
function safeCwd(cwd) {
  return cwd
    .replace(/^([a-zA-Z]):\\?/, "$1-")
    .replace(/[<>:"/\\|?*\s]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

function normalizer(root) {
  const tokens = new Map();
  const forwardRoot = root.replaceAll("\\", "/");
  return {
    /** 记下会话 cwd 的 sanitize 形态，后面生成的文件名里会用到。 */
    addCwd(cwd) {
      tokens.set(safeCwd(path.resolve(cwd)), WORKSPACE_PLACEHOLDER);
    },
    text(value) {
      let out = String(value);
      for (const [needle, token] of tokens) out = out.split(needle).join(token);
      // state.json 里的 Windows 路径在 JSON 文本里是 `C:\Users\...`（双反斜杠），
      // 先拼回单斜杠再替换 `<root>`，否则只会得到 `C://Users//...`。
      out = out.split("\\\\").join("/");
      out = out.split(forwardRoot).join(ROOT_PLACEHOLDER);
      out = out.split(root).join(ROOT_PLACEHOLDER);
      return out.split("\\").join("/");
    },
    deep(value) {
      if (typeof value === "string") return this.text(value);
      if (Array.isArray(value)) return value.map((item) => this.deep(item));
      if (value && typeof value === "object") {
        return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, this.deep(item)]));
      }
      return value;
    },
  };
}

/** fixture 里的 `<root>` 换成真实路径（正斜杠，Node 的 fs/path 都认）。 */
function materialize(text, root) {
  return String(text).replaceAll(ROOT_PLACEHOLDER, root.replaceAll("\\", "/"));
}

function materializeDeep(value, root) {
  if (typeof value === "string") return materialize(value, root);
  if (Array.isArray(value)) return value.map((item) => materializeDeep(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, materializeDeep(item, root)]),
    );
  }
  return value;
}

function seedStateOf(testCase) {
  return testCase.seed["sessions/state.json"] ?? null;
}

function seedSideWillClear(testCase) {
  const raw = seedStateOf(testCase);
  if (!raw) return false;
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return false;
  }
  const side = parsed?.sideLastSessionFile;
  if (typeof side !== "string") return false;
  const sideDir = `${ROOT_PLACEHOLDER}/sessions/side`;
  const relative = path.posix.relative(sideDir, side.split("\\").join("/"));
  if (!relative || relative.startsWith("..") || relative.includes("/")) return false;
  if (!relative.endsWith(".jsonl")) return false;
  return !(`sessions/side/${relative}` in testCase.seed);
}

// ---------------------------------------------------------------------------
// 用例表落盘
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(nodeDir, { recursive: true });
  const table = {
    clock: BASE_ISO,
    root: ROOT_PLACEHOLDER,
    cases: CASES.map((testCase) => ({
      name: testCase.name,
      seedState: seedStateOf(testCase),
      seed: testCase.seed,
      workspace: `${ROOT_PLACEHOLDER}/${testCase.workspace}`,
      steps: testCase.steps,
    })),
  };
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(table, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${CASES.length} session-state cases to meowcode-rs/fixtures/session-state/cases.json`);
}

// ---------------------------------------------------------------------------
// 录制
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

/**
 * 录 `state.json` 的原始字节：路径先归一化（`<root>` / `<workspace>` / 正斜杠）再转 base64，
 * 这样 fixture 在 Windows 录、Linux 跑都能逐字节回放。`state.json` 里只有路径，反斜杠换成
 * 正斜杠不会碰到别的语义。
 */
async function readStateSnapshot(file, normalize) {
  let bytes;
  try {
    bytes = await readFile(file);
  } catch (error) {
    if (error.code === "ENOENT") return { raw: null, json: null };
    throw error;
  }
  const text = normalize.text(bytes.toString("utf8"));
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {
    // 损坏的种子文件照样要录原始字节
  }
  return { raw: Buffer.from(text, "utf8").toString("base64"), json };
}

async function request(baseUrl, method, pathname, body) {
  const init = {
    method,
    headers: { authorization: `Bearer ${TOKEN}` },
  };
  if (body !== undefined) {
    init.headers["content-type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  const response = await fetch(`${baseUrl}${pathname}`, init);
  const text = await response.text();
  return { status: response.status, body: text ? JSON.parse(text) : null };
}

/**
 * 路由响应只留与「当前会话是谁」有关的部分：`id` 之类会随会话创建顺序变化的字段不录，
 * fixture 才能重复生成而逐字节不变。
 */
function project(observation) {
  if (!observation.body) return { status: observation.status, body: null };
  const body = observation.body;
  return {
    status: observation.status,
    body: {
      ...(typeof body.cwd === "string" ? { cwd: body.cwd } : {}),
      ...(typeof body.filePath === "string" ? { filePath: body.filePath } : {}),
      ...(body.error ? { error: body.error } : {}),
    },
  };
}

/** 一次路由动作 → 它对 state.json 的那次写（没有写就是空数组）。 */
function opsFor(action, observation) {
  if (observation.status !== 200) return [];
  const filePath = observation.body?.filePath;
  if (typeof filePath !== "string") return [];
  if (action.post === "/session/switch" || action.post === "/session/new") {
    return [{ op: "remember", file: filePath }];
  }
  if (action.post === "/side/session/new") {
    return [{ op: "sideLast", file: filePath }];
  }
  return [];
}

async function recordOne(testCase, startServer) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-session-state-"));
  const normalize = normalizer(root);
  normalize.addCwd(path.join(root, "workspace"));
  const stateFile = path.join(root, "sessions", "state.json");
  try {
    await mkdir(path.join(root, "sessions"), { recursive: true });
    await mkdir(path.join(root, "workspace"), { recursive: true });
    await mkdir(path.join(root, "other-workspace"), { recursive: true });
    for (const [relative, content] of Object.entries(testCase.seed)) {
      const target = path.join(root, relative);
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, materialize(content, root), "utf8");
    }

    applyEnv(buildEnv(root));
    const server = await startServer({ port: 0, token: TOKEN });
    const baseUrl = `http://127.0.0.1:${server.address().port}`;
    const startupOps = [];
    try {
      const active = await request(baseUrl, "GET", "/session");
      const side = await request(baseUrl, "GET", "/side/session");
      if (active.status === 200) {
        startupOps.push({ op: "remember", file: active.body.filePath });
      }
      if (seedSideWillClear(testCase)) {
        startupOps.push({ op: "clearSide" });
      }
      const steps = [
        {
          label: "startup",
          ops: startupOps,
          state: await readStateSnapshot(stateFile, normalize),
        },
      ];
      for (const action of testCase.steps) {
        if (action.concurrent) {
          const results = await Promise.all(
            action.concurrent.map(async (sub) => {
              const observation = await request(
                baseUrl,
                sub.post ? "POST" : "GET",
                sub.post ?? sub.get,
                sub.body === undefined ? undefined : materializeDeep(sub.body, root),
              );
              return { sub, observation };
            }),
          );
          const ops = results.flatMap(({ sub, observation }) => opsFor(sub, observation));
          steps.push({
            label: "concurrent",
            ops: [{ op: "concurrent", ops }],
            state: await readStateSnapshot(stateFile, normalize),
            observations: results.map(({ sub, observation }) => ({
              request: sub.post ? `POST ${sub.post}` : `GET ${sub.get}`,
              ...project(observation),
            })),
          });
          continue;
        }
        const method = action.post ? "POST" : "GET";
        const pathname = action.post ?? action.get;
        const observation = await request(
          baseUrl,
          method,
          pathname,
          action.body === undefined ? undefined : materializeDeep(action.body, root),
        );
        steps.push({
          label: `${method} ${pathname}`,
          ops: opsFor(action, observation),
          state: await readStateSnapshot(stateFile, normalize),
          observation: project(observation),
        });
      }
      const recording = {
        name: testCase.name,
        clock: BASE_ISO,
        seedState: seedStateOf(testCase),
        steps,
      };
      return normalize.deep(recording);
    } finally {
      await server.shutdown("test");
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function record(only) {
  const selected = CASES.filter((testCase) => !only || testCase.name.includes(only));
  if (selected.length === 0) throw new Error(`没有匹配的用例：${only}`);
  const { startServer } = await import(pathToFileURL(serverScript).href);
  await mkdir(nodeDir, { recursive: true });
  for (const testCase of selected) {
    const recording = await recordOne(testCase, startServer);
    await writeFile(
      path.join(nodeDir, `${testCase.name}.json`),
      `${JSON.stringify(recording, null, 2)}\n`,
      "utf8",
    );
    console.log(`recorded ${testCase.name}`);
  }
  console.log(`recorded ${selected.length} session-state cases to meowcode-rs/fixtures/session-state/node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(process.argv[3]);
} else {
  console.error("usage: node scripts/rust-session-state-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
