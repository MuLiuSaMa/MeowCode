#!/usr/bin/env node
/**
 * 工作区文件路由的契约 fixtures（`meowcode-rs/fixtures/workspace/`）：
 * `GET /workspace/dir`、`GET /workspace/file`、`GET /workspace/raw`。
 *
 *   node scripts/rust-workspace-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-workspace-contract.mjs record   用 Node 服务端逐个跑用例，录状态码、
 *                                                     响应头与响应体到 `node/<name>.json`
 *   node scripts/rust-workspace-contract.mjs record <name-filter>
 *
 * 超过 64KiB 的响应体只录长度（1MB / 20MB 边界用例）：内容相等由小文件用例钉住，
 * 边界用例要防的是「上限算错」，长度足够。
 *
 * 每个用例一个全新的 Node 进程 + 一份全新的树（当前会话的恢复是进程级一次性行为）。
 */
import { execFileSync, fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "workspace");
const nodeDir = path.join(fixturesDir, "node");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "workspace-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const BIG_BODY_LIMIT = 64 * 1024;

const sessionHeader = (id, cwdSubdir) =>
  `${JSON.stringify({
    type: "session",
    version: 1,
    id,
    cwd: `${ROOT_PLACEHOLDER}/${cwdSubdir}`,
    createdAt: "2026-01-01T00:00:00.000Z",
  })}\n`;

const sessionState = (file) =>
  JSON.stringify({
    version: 1,
    lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/${file}`,
    updatedAt: "2026-01-01T00:00:00.000Z",
  });

const BASE_TREE = {
  "sessions/s1.jsonl": sessionHeader("s1", "ws"),
  "sessions/state.json": sessionState("s1.jsonl"),
  "ws/a.txt": "hello\nworld\n",
  "ws/b.txt": "bee\n",
  "ws/crlf.txt": "one\r\ntwo\r\n",
  "ws/sub/inner.txt": "inner\n",
  // CJK 名字只放在 `ws/cjk/` 下、且每层只有一个条目：Node 的 localeCompare 用宿主默认 locale
  // （zh-CN 把汉字排在拉丁前、汉字之间按拼音），Rust 钉 ICU 的 en（汉字在后、按 Unicode 序），
  // 混排与汉字之间的顺序都是已知偏差，不进契约——根目录只放拉丁名，CJK 目录每层单条目。
  // 也不放仅大小写不同的同名文件：Windows 上它们是同一个文件，两边物化顺序不同会互相覆盖。
  "ws/cjk/中文目录/中文.txt": "中文内容\n",
  "ws/empty.txt": "",
  "outside/secret.txt": "secret\n",
};

const binary = (size, nulAt) => {
  const bytes = Buffer.alloc(size, 0x61);
  if (nulAt !== undefined) bytes[nulAt] = 0;
  return bytes.toString("binary");
};

/** `Buffer.from(text, "binary")` 落盘：录制器按 latin1 写字节。 */
const SMALL_TREE = {
  "ws/nul-early.bin": binary(64, 0),
  "ws/nul-8191.bin": binary(9_000, 8_191),
  "ws/nul-8192.bin": binary(9_000, 8_192),
  "ws/bad-utf8.bin": Buffer.from([0x61, 0xff, 0xfe, 0x62]).toString("binary"),
  "ws/pic.png": Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).toString("binary"),
  "ws/no-ext": "plain\n",
};

/** 只在 `big: true` 的用例里生成：每个用例都写 40MB 会把录制拖成分钟级。 */
const BIG_TREE = {
  "ws/exact-1mb.txt": "a".repeat(1_000_000),
  "ws/over-1mb.txt": "a".repeat(1_000_001),
  "ws/exact-20mb.bin": "b".repeat(20_000_000),
  "ws/over-20mb.bin": "b".repeat(20_000_001),
};

const req = (pathname, query = []) => ({ pathname, query });

function buildCases() {
  const cases = [];
  const add = (name, request, extra = {}) =>
    cases.push({
      name,
      request,
      ...(extra.tree ? { tree: extra.tree } : {}),
      ...(extra.big ? { big: true } : {}),
    });

  // ---- /workspace/dir ----
  add("dir.no-path", req("/workspace/dir"));
  add("dir.dot", req("/workspace/dir", [["path", "."]]));
  add("dir.blank", req("/workspace/dir", [["path", "   "]]));
  add("dir.sub", req("/workspace/dir", [["path", "sub"]]));
  add("dir.cjk", req("/workspace/dir", [["path", "cjk"]]));
  add("dir.cjk-inner", req("/workspace/dir", [["path", "cjk/中文目录"]]));
  add("dir.missing", req("/workspace/dir", [["path", "nope"]]));
  add("dir.file-as-dir", req("/workspace/dir", [["path", "a.txt"]]));
  add("dir.outside-relative", req("/workspace/dir", [["path", "../outside"]]));
  add("dir.outside-absolute", req("/workspace/dir", [["path", `${ROOT_PLACEHOLDER}/outside`]]));
  add("dir.inside-absolute", req("/workspace/dir", [["path", `${ROOT_PLACEHOLDER}/ws/sub`]]));
  add("dir.sorted", req("/workspace/dir"), {
    tree: { "ws/Zeta/x": "z", "ws/alpha/x": "a", "ws/Beta/x": "b", "ws/zeta.txt": "1" },
  });
  add("dir.empty", req("/workspace/dir", [["path", "sub"]]), { tree: { "ws/sub/.keep": "" } });

  // ---- /workspace/file ----
  add("file.ok", req("/workspace/file", [["path", "a.txt"]]));
  add("file.crlf", req("/workspace/file", [["path", "crlf.txt"]]));
  add("file.cjk", req("/workspace/file", [["path", "cjk/中文目录/中文.txt"]]));
  add("file.empty", req("/workspace/file", [["path", "empty.txt"]]));
  add("file.trimmed", req("/workspace/file", [["path", "  a.txt  "]]));
  add("file.missing", req("/workspace/file", [["path", "nope.txt"]]));
  add("file.directory", req("/workspace/file", [["path", "sub"]]));
  add("file.outside", req("/workspace/file", [["path", "../outside/secret.txt"]]));
  add("file.blank-path", req("/workspace/file", [["path", "  "]]));
  add("file.no-path", req("/workspace/file"));
  add("file.exact-1mb", req("/workspace/file", [["path", "exact-1mb.txt"]]), { big: true });
  add("file.over-1mb", req("/workspace/file", [["path", "over-1mb.txt"]]), { big: true });
  add("file.nul-early", req("/workspace/file", [["path", "nul-early.bin"]]));
  add("file.nul-8191", req("/workspace/file", [["path", "nul-8191.bin"]]));
  add("file.nul-8192", req("/workspace/file", [["path", "nul-8192.bin"]]));
  add("file.bad-utf8", req("/workspace/file", [["path", "bad-utf8.bin"]]));

  // ---- /workspace/raw ----
  add("raw.png", req("/workspace/raw", [["path", "pic.png"]]));
  add("raw.txt", req("/workspace/raw", [["path", "a.txt"]]));
  add("raw.no-ext", req("/workspace/raw", [["path", "no-ext"]]));
  add("raw.cjk", req("/workspace/raw", [["path", "cjk/中文目录/中文.txt"]]));
  add("raw.missing", req("/workspace/raw", [["path", "nope.bin"]]));
  add("raw.directory", req("/workspace/raw", [["path", "sub"]]));
  add("raw.outside", req("/workspace/raw", [["path", "../outside/secret.txt"]]));
  add("raw.blank-path", req("/workspace/raw", [["path", ""]]));
  add("raw.exact-20mb", req("/workspace/raw", [["path", "exact-20mb.bin"]]), { big: true });
  add("raw.over-20mb", req("/workspace/raw", [["path", "over-20mb.bin"]]), { big: true });

  // ---- 无活动会话 ----
  add("dir.no-session", req("/workspace/dir"), { tree: { "sessions/state.json": "" } });
  add("file.no-session", req("/workspace/file", [["path", "a.txt"]]), {
    tree: { "sessions/state.json": "" },
  });
  add("raw.no-session", req("/workspace/raw", [["path", "a.txt"]]), {
    tree: { "sessions/state.json": "" },
  });

  return cases;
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
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "ws"),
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
      () => reject(new Error(`Agent server not ready in 60s\n${stderr}`)),
      60_000,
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
  return { child, ready, exited };
}

async function shutdown(server) {
  server.child.send({ type: "shutdown" }, () => undefined);
  await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
  if (server.child.exitCode === null && server.child.signalCode === null) {
    try {
      execFileSync("taskkill", ["/T", "/F", "/PID", String(server.child.pid)], { stdio: "ignore" });
    } catch {
      /* 已经退出了 */
    }
  }
}

const toPosix = (root) => root.split(path.sep).join("/");
const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(toPosix(root));

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree)) {
    const file = path.join(root, ...relative.split("/"));
    await mkdir(path.dirname(file), { recursive: true });
    const text = substitute(content, root);
    // latin1 写入：让二进制用例的字节原样落盘
    await writeFile(file, Buffer.from(text, "latin1"));
  }
}

function formUrlencodeComponent(text) {
  let out = "";
  for (const byte of Buffer.from(text, "utf8")) {
    const character = String.fromCharCode(byte);
    if (/[A-Za-z0-9*\-._]/.test(character)) out += character;
    else if (character === " ") out += "+";
    else out += `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
  }
  return out;
}

async function recordOne(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-workspace-"));
  try {
    await mkdir(path.join(root, "sessions"), { recursive: true });
    await materialize(root, {
      ...BASE_TREE,
      ...SMALL_TREE,
      ...(testCase.big ? BIG_TREE : {}),
      ...(testCase.tree ?? {}),
    });
    const server = startNodeServer(buildEnv(root));
    const url = await server.ready;
    const query = testCase.request.query
      .map(
        ([key, value]) =>
          // 查询值里也可能有 `<root>`（绝对路径用例）
          `${formUrlencodeComponent(key)}=${formUrlencodeComponent(substitute(value, root))}`,
      )
      .join("&");
    const target = `${url}${testCase.request.pathname}${query ? `?${query}` : ""}`;
    const response = await fetch(target, { headers: { Authorization: `Bearer ${TOKEN}` } });
    const body = Buffer.from(await response.arrayBuffer());
    const recording = {
      status: response.status,
      headers: {
        "content-type": response.headers.get("content-type"),
        "cache-control": response.headers.get("cache-control"),
      },
      bodyLength: body.length,
    };
    if (body.length <= BIG_BODY_LIMIT) {
      recording.bodyText = body.toString("utf8");
    }
    await shutdown(server);
    return recording;
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function main() {
  const command = process.argv[2] ?? "record";
  const filter = process.argv[3];
  const cases = buildCases();

  if (command === "write") {
    await mkdir(fixturesDir, { recursive: true });
    await writeFile(
      path.join(fixturesDir, "cases.json"),
      `${JSON.stringify(
        {
          token: TOKEN,
          rootPlaceholder: ROOT_PLACEHOLDER,
          base: { ...BASE_TREE, ...SMALL_TREE },
          cases: cases.map((testCase) => ({
            name: testCase.name,
            tree: testCase.tree ?? {},
            ...(testCase.big ? { big: true } : {}),
            request: testCase.request,
          })),
        },
        null,
        2,
      )}\n`,
      "utf8",
    );
    console.log(`wrote ${cases.length} workspace cases to meowcode-rs/fixtures/workspace/cases.json`);
    return;
  }

  const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
  if (command === "record") {
    await mkdir(nodeDir, { recursive: true });
    for (const testCase of selected) {
      const recording = await recordOne(testCase);
      await writeFile(
        path.join(nodeDir, `${testCase.name}.json`),
        `${JSON.stringify(recording, null, 2)}\n`,
        "utf8",
      );
    }
    console.log(`recorded ${selected.length} workspace cases from the Node server`);
    return;
  }

  if (command === "check") {
    let failed = 0;
    for (const testCase of selected) {
      const recording = await recordOne(testCase);
      const stored = JSON.parse(await readFile(path.join(nodeDir, `${testCase.name}.json`), "utf8"));
      if (JSON.stringify(recording) !== JSON.stringify(stored)) {
        failed += 1;
        console.error(`${testCase.name}: recording is stale`);
      }
    }
    console.log(`${selected.length - failed}/${selected.length} recordings match Node`);
    if (failed) process.exitCode = 1;
    return;
  }

  throw new Error(`unknown command: ${command}`);
}

await main();
