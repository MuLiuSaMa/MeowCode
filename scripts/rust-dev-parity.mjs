// 开发期双端对照：同一个临时根上先后拉起 Node 服务端与 Rust 旁路，逐条比只读路由的
// 状态码与响应体。和 `rust-*-contract.mjs` 的区别是**不录制**——它直接问两个真实进程，
// 用来看「新迁的这批路由在真实工作区里到底一样不一样」。
//
// 用法：node scripts/rust-dev-parity.mjs
//   RUST_EXE  自定义 Rust 可执行文件（默认 target/debug/meow-agent-server(.exe)）
//   ONLY=...  只跑名字里含该子串的路由
//
// 归一化：绝对路径换 `<root>`；易变字段（时间戳、uuid、pid、turnId）换占位符；JSON 按键排序后比较。
// 退出码：0 = 全部一致；1 = 有差异（逐条打印）。

import { spawn } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const TOKEN = "parity-token";
const rustExe =
  process.env.RUST_EXE ??
  path.join(
    repoRoot,
    "meowcode-rs",
    "target",
    "debug",
    process.platform === "win32" ? "meow-agent-server.exe" : "meow-agent-server",
  );

function baseEnv(home) {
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
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(home, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(home, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(home, "workspace"),
    MEOWCODE_MARKETPLACE_DIR: path.join(home, "marketplace"),
    // 与桌面端同一口径：内置插件根（`<agent-server>/dist/plugins/builtin`）
    MEOWCODE_BUILTIN_PLUGINS_DIR: path.join(repoRoot, "dist", "plugins", "builtin"),
    MEOWCODE_PROVIDER_ID: "stub",
    MEOWCODE_PROVIDERS: JSON.stringify([
      {
        id: "stub",
        name: "Stub",
        protocol: "openai-chat-completions",
        baseUrl: "http://127.0.0.1:9/v1",
        model: "stub-model",
        contextWindow: 200000,
        maxTokens: 8192,
        inputModalities: ["text", "image"],
        enabled: true,
      },
    ]),
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: [] }),
    MEOWCODE_SELF_LEARNING: "0",
    MEOWCODE_MEMORY: "1",
  };
}

/** 聊天式握手：Node 走 IPC 的 `ready` 消息，Rust 走 stdout 的一行 JSON。 */
function spawnServer(command, args, env, how) {
  const child = spawn(command, args, {
    cwd: repoRoot,
    env,
    stdio: ["pipe", "pipe", "pipe", ...(how === "ipc" ? ["ipc"] : [])],
    windowsHide: true,
  });
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4000);
  });
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`${command} not ready in 25s\n${stderr}`)), 25_000);
    const done = (url) => {
      clearTimeout(timer);
      resolve(url);
    };
    child.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`${command} exited before ready (${code})\n${stderr}`));
    });
    if (how === "ipc") {
      child.on("message", (message) => {
        if (message?.type === "ready" && message.url) done(message.url);
      });
      return;
    }
    let buffer = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buffer += chunk;
      let newline;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        try {
          const message = JSON.parse(line);
          if (message?.type === "ready" && message.url) done(message.url);
        } catch {
          // 非协议行忽略
        }
      }
    });
  });
  return { child, ready, stderr: () => stderr };
}

function normalize(value, home) {
  const text = JSON.stringify(value)
    .split(home.split("\\").join("\\\\"))
    .join("<root>")
    .split(home)
    .join("<root>");
  const parsed = JSON.parse(text);
  const scrub = (node) => {
    if (Array.isArray(node)) return node.map(scrub);
    if (!node || typeof node !== "object") return node;
    const out = {};
    for (const key of Object.keys(node).sort()) {
      if (/^(id|turnId|createdAt|updatedAt|time|timestamp|pid|uuid|roundId|compactionId)$/.test(key)) {
        out[key] = "<volatile>";
      } else if (/At$/.test(key) || /_at$/.test(key)) {
        out[key] = "<volatile>";
      } else {
        out[key] = scrub(node[key]);
      }
    }
    return out;
  };
  return JSON.stringify(scrub(parsed));
}

async function get(url, route) {
  const response = await fetch(`${url}${route}`, {
    headers: { authorization: `Bearer ${TOKEN}` },
    signal: AbortSignal.timeout(20_000),
  });
  const text = await response.text();
  return { status: response.status, text };
}

const ROUTES = [
  "/global/health",
  "/sessions",
  "/session",
  "/session/messages",
  "/session/plan",
  "/session/checkpoints",
  "/session/context",
  "/session/tools",
  "/rules",
  "/skills",
  "/agent-definitions",
  "/plugins",
  "/marketplace/mine",
  "/marketplace",
  "/config/providers",
  "/config/instructions",
  "/config/proxy",
  "/config/speech-style",
  "/config/sandbox",
  "/config/memory",
  "/config/learning",
  "/config/provider-fallback",
  "/config/aux-model",
  "/diagnostics/summary",
  "/diagnostics/traces",
  "/hooks/config",
  "/approval-rules",
];

async function main() {
  const home = await mkdtemp(path.join(os.tmpdir(), "meow-parity-"));
  const workspace = path.join(home, "workspace");
  await mkdir(path.join(workspace, ".meowcode", "rules"), { recursive: true });
  await mkdir(path.join(workspace, ".meowcode", "skills", "demo"), { recursive: true });
  await mkdir(path.join(home, "marketplace", "builtin-skills", "builtin-demo"), { recursive: true });
  await mkdir(path.join(home, "sessions"), { recursive: true });
  await writeFile(path.join(workspace, "AGENTS.md"), "# 规则\n\n- 说中文。\n", "utf8");
  await writeFile(
    path.join(workspace, ".meowcode", "rules", "style.md"),
    "---\ndescription: 风格\npriority: 10\n---\n\n回答简短。\n",
    "utf8",
  );
  await writeFile(
    path.join(workspace, ".meowcode", "skills", "demo", "SKILL.md"),
    "---\nname: demo\ndescription: 演示技能\n---\n\n正文\n",
    "utf8",
  );
  await writeFile(
    path.join(home, "marketplace", "builtin-skills", "builtin-demo", "SKILL.md"),
    "---\nname: builtin-demo\ndescription: 内置技能\n---\n\n正文\n",
    "utf8",
  );

  const env = baseEnv(home);
  const node = spawnServer(process.execPath, [path.join(repoRoot, "dist", "server", "server.js")], env, "ipc");
  const nodeUrl = await node.ready;
  let rust = null;
  try {
    // 让 Node 建一个会话：后面所有「当前会话」路由都要靠 state.json + 会话文件。
    const created = await fetch(`${nodeUrl}/session/new`, {
      method: "POST",
      headers: { authorization: `Bearer ${TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ cwd: workspace }),
      signal: AbortSignal.timeout(20_000),
    });
    if (created.status !== 200) {
      throw new Error(`creating a session failed: ${created.status} ${await created.text()}`);
    }

    rust = spawnServer(rustExe, [], env, "stdio");
    const rustUrl = await rust.ready;

    const only = process.env.ONLY ?? "";
    const routes = ROUTES.filter((route) => route.includes(only));
    let failed = 0;
    for (const route of routes) {
      const [nodeSide, rustSide] = await Promise.all([get(nodeUrl, route), get(rustUrl, route)]);
      const sameStatus = nodeSide.status === rustSide.status;
      let sameBody = true;
      let detail = "";
      try {
        sameBody = normalize(JSON.parse(nodeSide.text), home) === normalize(JSON.parse(rustSide.text), home);
      } catch {
        sameBody = nodeSide.text === rustSide.text;
      }
      if (process.env.PARITY_DUMP) {
        const slug = route.replace(/[^a-z0-9]+/gi, "_");
        await writeFile(`${process.env.PARITY_DUMP}/${slug}.node.json`, nodeSide.text, "utf8");
        await writeFile(`${process.env.PARITY_DUMP}/${slug}.rust.json`, rustSide.text, "utf8");
      }
      if (!sameStatus || !sameBody) {
        failed += 1;
        detail = [
          `  status node=${nodeSide.status} rust=${rustSide.status}`,
          `  node: ${nodeSide.text.slice(0, 900)}`,
          `  rust: ${rustSide.text.slice(0, 900)}`,
        ].join("\n");
        process.stderr.write(`MISMATCH ${route}\n${detail}\n`);
      } else {
        process.stdout.write(`ok ${route}\n`);
      }
    }
    process.stdout.write(`${routes.length - failed}/${routes.length} routes match\n`);
    if (failed) process.exitCode = 1;
  } finally {
    for (const server of [rust, node]) {
      if (!server) continue;
      server.child.kill();
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
    await rm(home, { recursive: true, force: true }).catch(() => undefined);
  }
}

await main();
