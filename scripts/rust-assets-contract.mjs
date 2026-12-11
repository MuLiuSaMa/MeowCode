#!/usr/bin/env node
/**
 * 资源路由的契约 fixtures（`meowcode-rs/fixtures/assets/`）：`GET /session/asset`（会话图片资产）
 * 与 `GET /workspace/stream`（视频 Range 流）。
 *
 *   node scripts/rust-assets-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-assets-contract.mjs record   用 Node 服务端逐个跑用例，把**状态码、全部响应头
 *                                                  与响应体字节**录到 `node/<name>.json`
 *   node scripts/rust-assets-contract.mjs record <name-filter>   只录匹配的几条
 *
 * Rust 侧（`meowcode-rs/meow-server/tests/assets_contract.rs`）用同一份树重放：逐字节比 body、
 * 逐头比（`date` / `connection` / `keep-alive` / `transfer-encoding` 是传输层头，两边天然不同，
 * 不参与比对）。二进制 body 用 base64 存。
 *
 * `<root>` 是用例专属临时目录的占位符，替换时统一转成**正斜杠**形式：会话文件里的 `cwd` 要拼进
 * JSON，Windows 反斜杠裸着进 JSON 会把文件弄坏；Node 与 Rust 都接受正斜杠路径。
 *
 * 每个用例一个全新的 Node 进程 + 一份全新的树：`state.json` 的当前会话恢复是进程级一次性行为。
 */
import { fork, execFileSync } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "assets");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "assets-contract-token";
const ROOT_PLACEHOLDER = "<root>";

// ---------------------------------------------------------------------------
// 共享树：两个会话（cwd 不同）+ 工作区文件 + 会话资产
// ---------------------------------------------------------------------------

const sessionHeader = (id, cwdSubdir) =>
  `${JSON.stringify({
    type: "session",
    version: 1,
    id,
    cwd: `${ROOT_PLACEHOLDER}/${cwdSubdir}`,
    createdAt: "2026-01-01T00:00:00.000Z",
  })}\n`;

/** `state.json`：Node 启动时按它恢复当前会话（Rust 侧 current_cwd 走同一份口径）。 */
const sessionState = (file) =>
  JSON.stringify({
    version: 1,
    lastSessionFile: `${ROOT_PLACEHOLDER}/sessions/${file}`,
    updatedAt: "2026-01-01T00:00:00.000Z",
  });

const BASE_TREE = {
  "sessions/a.jsonl": sessionHeader("session-a", "ws-a"),
  "sessions/b.jsonl": sessionHeader("session-b", "ws-b"),
  // 两个会话的同名视频内容不同：sessionId 命中哪一个，body 就应该是哪一份
  "ws-a/video.mp4": "AAAAA-in-ws-a",
  "ws-b/video.mp4": "BBBBB-in-ws-b",
  "ws-a/sub/v.mp4": "sub-video",
  "ws-a/中文 视频.mp4": "cjk-video",
  "ws-a/clip.txt": "plain text",
  "ws-a/empty.mp4": "",
  "ws-a/noext": "no-extension",
  "ws-a/.mp4": "dotfile",
  "ws-a/a.": "trailing-dot",
  "outside.mp4": "outside-video",
  "sessions/assets/session-a/pic.png": "png-bytes-here",
  "sessions/assets/session-a/note.jpg": "jpg-bytes",
  "sessions/assets/session-a/blob.bin": "bin-bytes",
  "sessions/assets/session-a/中文 名.png": "cjk-name",
  "sessions/assets/session-a/noext": "asset-noext",
  "sessions/assets/session-a/b": "file-named-b",
};

const CURRENT_A = { "sessions/state.json": sessionState("a.jsonl") };
const CURRENT_B = { "sessions/state.json": sessionState("b.jsonl") };

const asset = (file) => ({
  request: { pathname: "/session/asset", query: file === undefined ? [] : [["file", file]] },
});
const stream = (query, headers = {}) => ({
  request: { pathname: "/workspace/stream", query },
  headers,
});
const video = (relative, extra = []) => [["path", relative], ...extra];

const cases = [
  // ---- GET /session/asset ----
  { name: "asset.png", tree: {}, ...asset("session-a/pic.png") },
  { name: "asset.jpg", tree: {}, ...asset("session-a/note.jpg") },
  { name: "asset.unknown-extension", tree: {}, ...asset("session-a/blob.bin") },
  {
    // Windows 文件系统不区分大小写；MIME 仍按请求里的扩展名小写后查表
    name: "asset.uppercase-extension",
    tree: {},
    ...asset("session-a/PIC.PNG"),
  },
  {
    // Node 只解构 `file.split("/")` 的前两段：第三段起被忽略，读的还是 assets/session-a/pic.png
    name: "asset.three-segments-ignore-the-tail",
    tree: {},
    ...asset("session-a/pic.png/extra"),
  },
  {
    // 尾随空段同理：前两段是 session-a 与 b
    name: "asset.trailing-slash",
    tree: {},
    ...asset("session-a/b/"),
  },
  { name: "asset.dotdot", tree: {}, ...asset("session-a/../pic.png") },
  { name: "asset.backslash", tree: {}, ...asset("session-a\\pic.png") },
  { name: "asset.blank", tree: {}, ...asset("   ") },
  { name: "asset.no-file-param", tree: {}, ...asset(undefined) },
  { name: "asset.empty-file-name", tree: {}, ...asset("session-a/") },
  { name: "asset.slash-only", tree: {}, ...asset("/") },
  { name: "asset.dot-segment", tree: {}, ...asset("session-a/.") },
  { name: "asset.missing", tree: {}, ...asset("session-a/ghost.png") },
  { name: "asset.cjk-and-space", tree: {}, ...asset("session-a/中文 名.png") },
  { name: "asset.trimmed", tree: {}, ...asset(" session-a/pic.png ") },

  // ---- GET /workspace/stream：无会话 ----
  { name: "stream.no-session", tree: {}, ...stream(video("video.mp4")) },
  {
    name: "stream.no-session-with-unknown-session-id",
    tree: {},
    ...stream(video("video.mp4", [["sessionId", "ghost"]])),
  },

  // ---- GET /workspace/stream：整文件与路径解析 ----
  { name: "stream.whole-file", tree: CURRENT_A, ...stream(video("video.mp4")) },
  { name: "stream.relative-subdirectory", tree: CURRENT_A, ...stream(video("sub/v.mp4")) },
  {
    name: "stream.absolute-path",
    tree: CURRENT_A,
    ...stream(video(`${ROOT_PLACEHOLDER}/ws-a/video.mp4`)),
  },
  {
    // 绝对路径不做工作区边界校验（与 show_video 一致）
    name: "stream.absolute-path-outside-workspace",
    tree: CURRENT_A,
    ...stream(video(`${ROOT_PLACEHOLDER}/outside.mp4`)),
  },
  { name: "stream.cjk-path", tree: CURRENT_A, ...stream(video("中文 视频.mp4")) },
  { name: "stream.trimmed-path", tree: CURRENT_A, ...stream(video("  video.mp4  ")) },
  {
    name: "stream.uppercase-extension",
    tree: CURRENT_A,
    ...stream(video("VIDEO.MP4")),
  },
  {
    name: "stream.escapes-workspace",
    tree: CURRENT_A,
    ...stream(video("../outside.mp4")),
  },

  // ---- GET /workspace/stream：Range ----
  { name: "stream.range-first-bytes", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=0-3" }) },
  { name: "stream.range-middle", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=4-8" }) },
  { name: "stream.range-open-end", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=5-" }) },
  {
    // Node 的 `-N` 是 0..=N（不是尾 N 字节）
    name: "stream.range-suffix-is-a-prefix",
    tree: CURRENT_A,
    ...stream(video("video.mp4"), { range: "bytes=-5" }),
  },
  { name: "stream.range-suffix-zero", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=-0" }) },
  { name: "stream.range-dash-only", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=-" }) },
  { name: "stream.range-last-byte", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=12-" }) },
  { name: "stream.range-reversed", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=5-2" }) },
  { name: "stream.range-start-past-the-end", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=13-" }) },
  {
    name: "stream.range-huge-start",
    tree: CURRENT_A,
    ...stream(video("video.mp4"), { range: "bytes=99999999999999999999-" }),
  },
  {
    name: "stream.range-huge-end",
    tree: CURRENT_A,
    ...stream(video("video.mp4"), { range: "bytes=0-99999999999999999999" }),
  },
  { name: "stream.range-garbage", tree: CURRENT_A, ...stream(video("video.mp4"), { range: "bytes=abc" }) },
  {
    // 正则 `^bytes=` 区分大小写，不匹配即整文件
    name: "stream.range-case-sensitive",
    tree: CURRENT_A,
    ...stream(video("video.mp4"), { range: "Bytes=0-3" }),
  },
  {
    name: "stream.range-multiple",
    tree: CURRENT_A,
    ...stream(video("video.mp4"), { range: "bytes=0-3,5-6" }),
  },
  {
    // 头值先 trim 再匹配正则
    name: "stream.range-padded",
    tree: CURRENT_A,
    ...stream(video("video.mp4"), { range: "  bytes=0-3  " }),
  },

  // ---- GET /workspace/stream：扩展名与文件状态 ----
  { name: "stream.unsupported-extension", tree: CURRENT_A, ...stream(video("clip.txt")) },
  { name: "stream.dotfile-extension", tree: CURRENT_A, ...stream(video(".mp4")) },
  { name: "stream.trailing-dot-extension", tree: CURRENT_A, ...stream(video("a.")) },
  { name: "stream.missing-file", tree: CURRENT_A, ...stream(video("ghost.mp4")) },
  { name: "stream.empty-file", tree: CURRENT_A, ...stream(video("empty.mp4")) },
  { name: "stream.path-missing", tree: CURRENT_A, ...stream([["sessionId", "session-a"]]) },
  { name: "stream.path-blank", tree: CURRENT_A, ...stream(video("   ")) },

  // ---- GET /workspace/stream：sessionId ----
  {
    // 两个会话的 cwd 不同、视频内容不同：sessionId 指向当前会话时用它的 cwd，而不是另一个
    name: "stream.session-id-of-the-current-session",
    tree: CURRENT_A,
    ...stream(video("video.mp4", [["sessionId", "session-a"]])),
  },
  {
    name: "stream.session-id-of-the-current-session-b",
    tree: CURRENT_B,
    ...stream(video("video.mp4", [["sessionId", "session-b"]])),
  },
  {
    // 会话目录里没有这个 id：回落到当前会话（A）
    name: "stream.session-id-unknown-falls-back",
    tree: CURRENT_A,
    ...stream(video("video.mp4", [["sessionId", "ghost"]])),
  },
  {
    // `?.trim() || undefined`：空白等于没传
    name: "stream.session-id-blank-falls-back",
    tree: CURRENT_A,
    ...stream(video("video.mp4", [["sessionId", "   "]])),
  },
  {
    name: "stream.session-id-trimmed",
    tree: CURRENT_A,
    ...stream(video("video.mp4", [["sessionId", " session-a "]])),
  },
];

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(
      {
        token: TOKEN,
        rootPlaceholder: ROOT_PLACEHOLDER,
        base: BASE_TREE,
        cases: cases.map((testCase) => ({
          name: testCase.name,
          tree: testCase.tree ?? {},
          request: testCase.request,
          headers: testCase.headers ?? {},
        })),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} asset cases to meowcode-rs/fixtures/assets/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

/** 不继承外层环境里的 MEOWCODE_*：home 与会话目录都指向临时目录，量的是服务端本身。 */
function buildEnv(root, token) {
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
    MEOWCODE_SERVER_TOKEN: token,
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
  return { child, ready, exited, stderr: () => stderr };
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

/** 正斜杠形式：`cwd` 要嵌进会话文件的 JSON，反斜杠会破坏 JSON。 */
const toPosix = (root) => root.split(path.sep).join("/");
const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(toPosix(root));

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const file = path.join(root, ...relative.split("/"));
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, substitute(content, root), "utf8");
  }
}

/** `new URLSearchParams(obj)` 的编码：空格变 `+`，其余非 `A-Za-z0-9*-._` 百分号编码。 */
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

async function record(filter) {
  const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
  if (selected.length === 0) {
    console.error(`no case matches ${filter}`);
    process.exitCode = 1;
    return;
  }
  const recordings = path.join(fixturesDir, "node");
  if (!filter) await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });

  for (const testCase of selected) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-assets-contract-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, BASE_TREE);
      await materialize(root, testCase.tree);

      const server = startNodeServer(buildEnv(root, TOKEN));
      const baseUrl = await server.ready;

      const query = testCase.request.query
        .map(([key, value]) => {
          const substituted = substitute(value, root);
          return `${formUrlencodeComponent(key)}=${formUrlencodeComponent(substituted)}`;
        })
        .join("&");
      const url = `${baseUrl}${testCase.request.pathname}${query ? `?${query}` : ""}`;
      const response = await fetch(url, {
        headers: { authorization: `Bearer ${TOKEN}`, ...testCase.headers },
        signal: AbortSignal.timeout(60_000),
      });
      const body = Buffer.from(await response.arrayBuffer());
      const headers = Object.fromEntries(
        [...response.headers].sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0)),
      );
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({ status: response.status, headers, bodyBase64: body.toString("base64") }, null, 2)}\n`,
        "utf8",
      );
      await shutdown(server);
      console.log(`recorded ${testCase.name}`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${selected.length} asset cases from the Node server to meowcode-rs/fixtures/assets/node`,
  );
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else {
  console.error("usage: node scripts/rust-assets-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
