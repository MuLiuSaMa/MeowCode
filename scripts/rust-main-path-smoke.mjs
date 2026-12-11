// 主路接管冒烟：**只拉起 Rust 服务端**（不启 Node），按桌面端的调用顺序走一遍
// 「建会话 → 读会话 → 工具/上下文 → 插件/配置 → 事件流 → 提交提示词 → 改名落盘」。
//
// 和 `rust-dev-parity.mjs` 的分工：那边比两个活进程的响应体，这边验证「没有 Node 也接得住」——
// 也就是主路模式（`MEOWCODE_SIDECAR_PRIMARY`）真正依赖的那批路由。
//
// 用法：node scripts/rust-main-path-smoke.mjs
//   RUST_EXE  自定义 Rust 可执行文件（默认 target/debug/meow-agent-server(.exe)）
//
// 退出码：0 = 全部通过；1 = 有失败（逐条打印状态码 / 响应片段）。

import { spawn } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const TOKEN = "main-path-token";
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
    MEOWCODE_BUILTIN_PLUGINS_DIR: path.join(repoRoot, "dist", "plugins", "builtin"),
    // 主线冒烟不连模型：provider 指向 9 号端口（连接必失败），
    // 验证的是「提交照样 202、回合在后台失败」而不是真的跑一个回合。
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
        enabled: true,
      },
    ]),
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: [] }),
    MEOWCODE_SELF_LEARNING: "0",
    MEOWCODE_MEMORY: "1",
  };
}

function spawnServer(command, env) {
  const child = spawn(command, [], {
    cwd: repoRoot,
    env,
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4000);
  });
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`${command} not ready in 25s\n${stderr}`)),
      25_000,
    );
    child.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`${command} exited before ready (${code})\n${stderr}`));
    });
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
          if (message?.type === "ready" && message.url) {
            clearTimeout(timer);
            resolve(message.url);
          }
        } catch {
          // 非协议行忽略
        }
      }
    });
  });
  return { child, ready, stderr: () => stderr };
}

const results = [];

function record(name, ok, detail) {
  results.push({ name, ok, detail });
  console.log(`${ok ? "ok" : "FAIL"} ${name}${detail ? ` — ${detail}` : ""}`);
}

async function main() {
  const home = await mkdtemp(path.join(os.tmpdir(), "meow-main-path-"));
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

  const env = baseEnv(home);
  const rust = spawnServer(rustExe, env);
  let base = null;
  try {
    base = await rust.ready;
    const auth = { authorization: `Bearer ${TOKEN}` };
    const json = (extra = {}) => ({ ...auth, "content-type": "application/json", ...extra });

    async function get(pathname) {
      const response = await fetch(`${base}${pathname}`, {
        headers: auth,
        signal: AbortSignal.timeout(15_000),
      });
      const text = await response.text();
      return { status: response.status, text, json: safeJson(text) };
    }

    async function send(method, pathname, body) {
      const response = await fetch(`${base}${pathname}`, {
        method,
        headers: json(),
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(15_000),
      });
      const text = await response.text();
      return { status: response.status, text, json: safeJson(text) };
    }

    // 1. 健康检查
    const health = await get("/global/health");
    record(
      "GET /global/health",
      health.status === 200,
      `status=${health.status} ${health.text.slice(0, 120)}`,
    );

    // 2. 建会话（主路模式下桌面端第一件事）
    const created = await send("POST", "/session/new", { cwd: workspace });
    record(
      "POST /session/new",
      created.status === 200 && typeof created.json?.id === "string",
      `status=${created.status} ${created.text.slice(0, 160)}`,
    );
    const sessionId = created.json?.id;

    // 3. 会话读面
    for (const pathname of ["/session", "/sessions", "/session/messages", "/session/plan"]) {
      const response = await get(pathname);
      const ok =
        response.status === 200 &&
        (pathname !== "/sessions" || (response.json?.sessions ?? []).length > 0);
      record(`GET ${pathname}`, ok, `status=${response.status} ${response.text.slice(0, 120)}`);
    }

    // 4. 工具目录 / 上下文（接手整张表后的关键读数）
    const tools = await get("/session/tools");
    const names = (tools.json?.tools ?? []).map((tool) => tool.name);
    record(
      "GET /session/tools",
      tools.status === 200 && names.includes("task") && names.includes("run_code"),
      `status=${tools.status} tools=${names.length}`,
    );
    const context = await get("/session/context");
    record(
      "GET /session/context",
      context.status === 200 && (context.json?.usedTokens ?? 0) > 0,
      `status=${context.status} usedTokens=${context.json?.usedTokens}`,
    );

    // 5. 列表族
    for (const pathname of [
      "/plugins",
      "/rules",
      "/memory",
      "/skills",
      "/agent-definitions",
      "/marketplace/mine",
      "/hooks/config",
      "/approval-rules",
      "/diagnostics/summary",
      "/diagnostics/traces",
    ]) {
      const response = await get(pathname);
      record(`GET ${pathname}`, response.status === 200, `status=${response.status}`);
    }
    const plugins = await get("/plugins");
    record(
      "GET /plugins has three builtins",
      (plugins.json?.plugins ?? []).length === 3,
      `plugins=${(plugins.json?.plugins ?? []).length}`,
    );

    // 6. 配置读写（主路接管后设置页只能问 Rust）
    for (const pathname of [
      "/config/providers",
      "/config/instructions",
      "/config/proxy",
      "/config/speech-style",
      "/config/sandbox",
      "/config/memory",
      "/config/learning",
      "/config/provider-fallback",
      "/config/aux-model",
    ]) {
      const response = await get(pathname);
      record(`GET ${pathname}`, response.status === 200, `status=${response.status}`);
    }
    const putProxy = await send("PUT", "/config/proxy", { mode: "direct" });
    const getProxy = await get("/config/proxy");
    record(
      "PUT /config/proxy round-trips",
      putProxy.status === 200 && getProxy.json?.mode === "direct",
      `put=${putProxy.status} mode=${getProxy.json?.mode}`,
    );

    // 7. 事件流：主路模式下界面连的是 Rust 的 /event
    const eventResponse = await fetch(`${base}/event`, {
      headers: { ...auth, accept: "text/event-stream" },
      signal: AbortSignal.timeout(5_000),
    });
    const contentType = eventResponse.headers.get("content-type") ?? "";
    let firstFrame = "";
    if (eventResponse.body) {
      const reader = eventResponse.body.getReader();
      try {
        const chunk = await reader.read();
        firstFrame = chunk.value ? new TextDecoder().decode(chunk.value) : "";
      } finally {
        await reader.cancel().catch(() => undefined);
      }
    }
    record(
      "GET /event is an SSE stream",
      eventResponse.status === 200 && contentType.includes("text/event-stream"),
      `status=${eventResponse.status} type=${contentType} first=${firstFrame.slice(0, 60)}`,
    );
    record("GET /event replays a frame", firstFrame.includes("data:"), firstFrame.slice(0, 80));

    // 8. 提交提示词：provider 打不通也要先回 202（回合在会话线程里跑）
    const prompt = await send("POST", "/session/prompt", { message: "main path smoke" });
    record(
      "POST /session/prompt",
      prompt.status === 202,
      `status=${prompt.status} ${prompt.text.slice(0, 120)}`,
    );

    // 9. 写路由：改名落盘后再读回来
    const titled = await send("PUT", "/session/title", { title: "main-path smoke" });
    const after = await get("/session");
    record(
      "PUT /session/title round-trips",
      titled.status === 200 && after.json?.title === "main-path smoke",
      `put=${titled.status} title=${JSON.stringify(after.json?.title)}`,
    );

    // 10. 插件 rpc 明确留在 Node：Rust 应当没有这条路由
    const rpc = await send("POST", "/plugins/extension-authoring/rpc", { method: "ping" });
    record(
      "POST /plugins/{id}/rpc is absent (Node-only)",
      rpc.status === 404 || rpc.status === 405,
      `status=${rpc.status}`,
    );

    // 11. 会话 id 一路可用
    record("session id survives the smoke", typeof sessionId === "string", String(sessionId));
  } finally {
    rust.child.kill();
    await new Promise((resolve) => setTimeout(resolve, 200));
    await rm(home, { recursive: true, force: true }).catch(() => undefined);
  }

  const failed = results.filter((result) => !result.ok);
  console.log(`${results.length - failed.length}/${results.length} checks passed`);
  if (failed.length) {
    console.error(`failed: ${failed.map((result) => result.name).join(", ")}`);
    process.exitCode = 1;
  }
}

function safeJson(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

await main();
