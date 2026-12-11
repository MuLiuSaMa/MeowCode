#!/usr/bin/env node
/**
 * 真实会话上的旁路一致性检查：同一批会话，Node 服务端与 Rust 旁路各跑一遍，逐字段比对。
 *
 *   pnpm build:agent && pnpm build:rust
 *   node scripts/rust-parity.mjs [--sessions <dir>] [--rust <exe>] [--json]
 *
 * - 默认读桌面端真实使用的会话目录（可被 --sessions 覆盖）。只读：会话文件先复制到两个
 *   临时目录，Node 与 Rust 各用一份副本——这样 Node 写下的 index.json / 影子索引不会
 *   替 Rust 挡掉「自己解析」这条路径，两边都是从零开始。
 * - 比对 /sessions 与一组检索词的 /sessions/search；响应里的会话目录前缀换成占位符后再比。
 * - 合成用例的逐字段契约在 meowcode-rs/meow-server/tests/contract.rs；这个脚本补的是真实数据的
 *   长尾：非 ASCII、奇怪的标题、各年代的会话头。
 */
import { fork, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { copyFile, mkdir, mkdtemp, readdir, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function parseArgs(argv) {
  const options = {
    sessions: "D:/MC/1/agent/sessions",
    rust: path.join(repoRoot, "meowcode-rs", "target", "release", "meow-agent-server.exe"),
    json: false,
  };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--json") options.json = true;
    else if (arg === "--sessions") options.sessions = argv[++index];
    else if (arg === "--rust") options.rust = argv[++index];
    else throw new Error(`unknown argument: ${arg}`);
  }
  return options;
}

/** 检索词：中英混排、大小写、路径片段、空结果、带过滤与条数限制，以及容易在长尾上分叉的写法
 *  （正则符号、全角字符、首尾空白、单个常见字）。 */
const searches = [
  { q: "session" },
  { q: "The" },
  { q: "错误" },
  { q: "parser" },
  { q: "index" },
  { q: "e" },
  { q: "Error" },
  { q: "修复" },
  { q: "ts" },
  { q: "zzzz-nothing-matches-this" },
  { q: "the", limit: "3" },
  { q: "a", limit: "999" },
  { q: "(" },
  { q: ")" },
  { q: "+" },
  { q: "=" },
  { q: "：" },
  { q: "，" },
  { q: "  session  " },
  { q: "SESSION" },
  { q: "的" },
  { q: "我" },
  { q: "D:\\MeowCode" },
  { q: "index", workspace: "D:/MeowCode" },
  { q: "的", workspace: "D:/NexBox", limit: "5" },
];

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

async function startNode(env) {
  const child = fork(path.join(repoRoot, "dist", "server", "server.js"), [], {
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
  const url = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`Node server not ready in 20s\n${stderr}`)), 20_000);
    child.on("message", (message) => {
      if (message?.type !== "ready" || !message.url) return;
      clearTimeout(timer);
      resolve(message.url);
    });
    void exited.then((code) => {
      clearTimeout(timer);
      reject(new Error(`Node server exited before ready (${code})\n${stderr}`));
    });
  });
  return {
    url,
    stop: async () => {
      if (child.connected) child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      if (child.exitCode === null && child.signalCode === null) child.kill();
    },
  };
}

async function startRust(exe, env) {
  const child = spawn(exe, [], { env, stdio: ["pipe", "pipe", "pipe"] });
  let buffer = "";
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4_000);
  });
  const exited = new Promise((resolve) => child.once("exit", resolve));
  const url = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`Rust sidecar not ready in 20s\n${stderr}`)), 20_000);
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buffer += chunk;
      let newline;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        if (!line.trim()) continue;
        let message;
        try {
          message = JSON.parse(line);
        } catch {
          continue;
        }
        if (message?.type === "ready" && message.url) {
          clearTimeout(timer);
          resolve(message.url);
        }
      }
    });
    void exited.then((code) => {
      clearTimeout(timer);
      reject(new Error(`Rust sidecar exited before ready (${code})\n${stderr}`));
    });
  });
  return {
    url,
    stop: async () => {
      child.stdin.end('{"type":"shutdown"}\n');
      await Promise.race([exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      if (child.exitCode === null && child.signalCode === null) child.kill();
    },
  };
}

function normalize(value, sessionsDir) {
  if (typeof value === "string") {
    return value.startsWith(sessionsDir) ? `<sessions>${value.slice(sessionsDir.length)}` : value;
  }
  if (Array.isArray(value)) return value.map((item) => normalize(item, sessionsDir));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, normalize(item, sessionsDir)]));
  }
  return value;
}

function firstDifference(expected, actual, pointer = "") {
  if (expected === actual) return null;
  if (Array.isArray(expected) && Array.isArray(actual)) {
    if (expected.length !== actual.length) return { pointer, expected: `${expected.length} items`, actual: `${actual.length} items` };
    for (let index = 0; index < expected.length; index += 1) {
      const found = firstDifference(expected[index], actual[index], `${pointer}/${index}`);
      if (found) return found;
    }
    return null;
  }
  if (expected && actual && typeof expected === "object" && typeof actual === "object") {
    for (const key of new Set([...Object.keys(expected), ...Object.keys(actual)])) {
      const found = firstDifference(expected[key], actual[key], `${pointer}/${key}`);
      if (found) return found;
    }
    return null;
  }
  const clip = (value) => {
    const text = JSON.stringify(value) ?? String(value);
    return text.length > 200 ? `${text.slice(0, 200)}…` : text;
  };
  return { pointer, expected: clip(expected), actual: clip(actual) };
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const names = (await readdir(options.sessions)).filter((name) => name.endsWith(".jsonl"));
  if (!names.length) throw new Error(`no .jsonl sessions under ${options.sessions}`);
  const totalBytes = (await Promise.all(names.map(async (name) => (await stat(path.join(options.sessions, name))).size))).reduce(
    (sum, size) => sum + size,
    0,
  );
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-parity-"));
  const token = randomBytes(24).toString("hex");
  const servers = [];
  const report = { sessions: names.length, megabytes: Math.round(totalBytes / 1048576), cases: [], mismatches: 0 };
  try {
    const copies = {};
    for (const side of ["node", "rust"]) {
      const home = path.join(root, side);
      const sessionsDir = path.join(home, "sessions");
      await mkdir(sessionsDir, { recursive: true });
      for (const name of names) await copyFile(path.join(options.sessions, name), path.join(sessionsDir, name));
      copies[side] = sessionsDir;
      const env = buildEnv(home, sessionsDir, token);
      const startedAt = performance.now();
      const server = side === "node" ? await startNode(env) : await startRust(options.rust, env);
      server.readyMs = Math.round(performance.now() - startedAt);
      servers.push(server);
      report[`${side}ReadyMs`] = server.readyMs;
    }
    const [node, rust] = servers;

    const request = async (baseUrl, requestPath) => {
      const response = await fetch(`${baseUrl}${requestPath}`, { headers: { authorization: `Bearer ${token}` } });
      return { status: response.status, body: await response.json() };
    };
    const cases = ["/sessions", ...searches.map((query) => `/sessions/search?${new URLSearchParams(query)}`)];
    for (const requestPath of cases) {
      const [fromNode, fromRust] = await Promise.all([
        request(node.url, requestPath).then((result) => normalize(result, copies.node)),
        request(rust.url, requestPath).then((result) => normalize(result, copies.rust)),
      ]);
      const difference =
        fromNode.status !== fromRust.status
          ? { pointer: "/status", expected: fromNode.status, actual: fromRust.status }
          : firstDifference(fromNode.body, fromRust.body);
      report.cases.push({ path: requestPath, ok: !difference });
      if (difference) {
        report.mismatches += 1;
        console.log(`MISMATCH ${requestPath}\n  at ${difference.pointer}\n    Node: ${difference.expected}\n    Rust: ${difference.actual}`);
      }
    }

    // /session/messages：Rust 只服务「当前会话」。先让 Node 切过去——它加载时可能补写恢复条目
    // （比如中断回合的 turn_end）——再把切换后的文件同步给 Rust 的副本并写出等价的 state.json。
    // 生产环境里两个进程读的就是同一个目录，这样比对才是同口径。
    const listed = (await request(node.url, "/sessions")).body.sessions ?? [];
    const sized = [];
    for (const summary of listed) sized.push({ summary, size: await stat(summary.filePath).then((info) => info.size, () => 0) });
    sized.sort((a, b) => b.size - a.size);
    for (const { summary, size } of sized.slice(0, 3)) {
      const label = `/session/messages (${(size / 1048576).toFixed(1)} MB session)`;
      const switched = await fetch(`${node.url}/session/switch`, {
        method: "POST",
        headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
        body: JSON.stringify({ filePath: summary.filePath }),
      });
      if (switched.status !== 200) {
        report.cases.push({ path: label, ok: null, skipped: `Node cannot switch: ${switched.status}` });
        console.log(`SKIPPED ${label}: Node cannot switch (${switched.status})`);
        continue;
      }
      const name = path.basename(summary.filePath);
      const rustFile = path.join(copies.rust, name);
      await copyFile(summary.filePath, rustFile);
      await writeFile(
        path.join(copies.rust, "state.json"),
        JSON.stringify({ version: 1, lastSessionFile: rustFile, updatedAt: new Date().toISOString() }),
      );
      const nodeStarted = performance.now();
      const fromNode = normalize((await request(node.url, "/session/messages")).body, copies.node);
      const nodeMs = performance.now() - nodeStarted;
      const rustStarted = performance.now();
      const fromRust = normalize((await request(rust.url, "/session/messages")).body, copies.rust);
      const rustMs = performance.now() - rustStarted;
      const difference = firstDifference(fromNode, fromRust);
      report.cases.push({ path: label, ok: !difference, nodeMs: Math.round(nodeMs), rustMs: Math.round(rustMs) });
      if (difference) {
        report.mismatches += 1;
        console.log(`MISMATCH ${label}\n  at ${difference.pointer}\n    Node: ${difference.expected}\n    Rust: ${difference.actual}`);
      } else {
        console.log(`${label}: identical (${fromNode.messages.length} messages); Node ${Math.round(nodeMs)}ms, Rust ${Math.round(rustMs)}ms`);
      }
    }
  } finally {
    for (const server of servers) await server.stop().catch(() => undefined);
    await rm(root, { recursive: true, force: true });
  }
  if (options.json) console.log(JSON.stringify(report, null, 2));
  else {
    console.log(
      `${report.sessions} sessions (${report.megabytes} MB); ready: Node ${report.nodeReadyMs}ms, Rust ${report.rustReadyMs}ms; ` +
        `${report.cases.length - report.mismatches}/${report.cases.length} responses identical`,
    );
  }
  if (report.mismatches) process.exitCode = 1;
}

await main();
