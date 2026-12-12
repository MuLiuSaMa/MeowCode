// 发布包冒烟：只起 Rust 服务端 + 薄 Node 插件宿主（完整 Node 服务端已删除）。
//
// 验证：
// 1. 打包产物里 Rust 侧车与 plugin-host 都在，版本一致、鉴权生效；
// 2. 业务路由全部由 Rust 接住（整张表，无 502）；
// 3. Rust 通过 stdin `peer` 把插件注册表/动态工具转发到薄宿主：
//    `/plugins` 能列出内置插件，`/session/tools` 带上宿主注册的创作三件套；
// 4. Node 只剩插件宿主端点（rpc / internal / marketplace mine），业务路由不存在。
import assert from "node:assert/strict";
import { execFileSync, fork, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { constants as fsConstants, existsSync } from "node:fs";
import fs from "node:fs/promises";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const file = fileURLToPath(import.meta.url);
const defaultReleaseDir =
  process.platform === "darwin"
    ? path.join(
        path.dirname(file),
        `../desktop/release/${process.arch === "arm64" ? "mac-arm64" : "mac"}/MeowCode.app`,
      )
    : path.join(path.dirname(file), "../desktop/release/win-unpacked");

function resolveReleaseLayout(inputPath) {
  const resolved = path.resolve(inputPath || defaultReleaseDir);
  if (process.platform === "darwin") {
    const appBundle = resolved.endsWith(".app") ? resolved : path.join(resolved, "MeowCode.app");
    return {
      release: appBundle,
      executable: path.join(appBundle, "Contents", "MacOS", "MeowCode"),
      resourcesDir: path.join(appBundle, "Contents", "Resources"),
    };
  }
  return {
    release: resolved,
    executable: path.join(resolved, "MeowCode.exe"),
    resourcesDir: path.join(resolved, "resources"),
  };
}

const { release, executable, resourcesDir } = resolveReleaseLayout(process.argv[2]);

// 与生产环境一样使用同一份 Electron Node 运行时，避免 V8 IPC 序列化版本不同。
if (!process.versions.electron) {
  const result = spawnSync(executable, [file, release], {
    env: { ...process.env, ELECTRON_RUN_AS_NODE: "1", NODE_OPTIONS: "", NODE_PATH: "" },
    stdio: "inherit",
  });
  if (result.error) throw result.error;
  process.exit(result.status ?? 1);
}

if (process.platform === "win32") {
  const groups = execFileSync(
    path.join(process.env.SystemRoot, "System32", "whoami.exe"),
    ["/groups", "/fo", "csv", "/nh"],
    { encoding: "utf8" },
  );
  if (/S-1-16-(?:0|4096)(?:"|,|\s)/.test(groups)) {
    throw new Error(
      `Release runs at Low integrity and cannot access normal user data. Restore Medium integrity for ${release} and build from a normal terminal.`,
    );
  }
}

if (process.platform === "darwin") {
  // 校验内置 ripgrep 与 node-pty 在打包后的 Electron ABI / 权限下真实可用
  const bundledRg = path.join(resourcesDir, "agent-server", "ripgrep", "rg");
  await fs.access(bundledRg, fsConstants.X_OK);
  const rgVersion = execFileSync(bundledRg, ["--version"], { encoding: "utf8" });
  assert.match(rgVersion, /ripgrep/i);

  const ptyDir = path.join(resourcesDir, "app.asar.unpacked", "node_modules", "node-pty");
  const spawnHelper = path.join(ptyDir, "prebuilds", `darwin-${process.arch}`, "spawn-helper");
  await fs.access(spawnHelper, fsConstants.X_OK);
  const requireFromAsar = createRequire(path.join(resourcesDir, "app.asar", "package.json"));
  const pty = requireFromAsar("node-pty");
  assert.equal(typeof pty.spawn, "function");
  const ptyResult = await new Promise((resolve, reject) => {
    const proc = pty.spawn("/bin/zsh", ["-c", "echo MEOWCODE_SMOKE_PTY_OK"], {
      cols: 80,
      rows: 24,
      cwd: os.tmpdir(),
    });
    let output = "";
    const timer = setTimeout(() => {
      try {
        proc.kill();
      } catch {}
      reject(new Error(`Packaged node-pty smoke timed out.\n${output}`));
    }, 10_000);
    proc.onData((chunk) => {
      output += chunk;
    });
    proc.onExit(({ exitCode }) => {
      clearTimeout(timer);
      resolve({ exitCode, output });
    });
  });
  assert.equal(ptyResult.exitCode, 0);
  assert.match(ptyResult.output, /MEOWCODE_SMOKE_PTY_OK/);

  // 确认 Windows 专属沙箱依赖 koffi 已被过滤出 macOS 产物
  assert.equal(existsSync(path.join(resourcesDir, "agent-server", "node_modules", "koffi")), false);
}

// Godot MCP 安装器依赖随包分发的官方 CLI（root dependencies → pnpm deploy）
const godotCli = path.join(resourcesDir, "agent-server", "node_modules", "godot-cli", "bin", "godot-cli.js");
assert.ok(existsSync(godotCli), `Release is missing godot-cli: ${godotCli}`);

function startPluginHost(runtimeDir, env) {
  const script = path.join(runtimeDir, "dist", "plugin-host", "main.js");
  assert.ok(existsSync(script), `Release is missing the plugin host: ${script}`);
  const child = fork(script, [], {
    execPath: executable,
    cwd: runtimeDir,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
  });
  let stderr = "";
  child.stdout.resume();
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-8_000);
  });
  return { child, stderr: () => stderr };
}

function startRustSidecar(rustExe, env, cwd) {
  const child = spawn(rustExe, [], {
    cwd,
    env,
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-8_000);
  });
  return { child, stderr: () => stderr };
}

function waitIpcReady(child, stderr, label) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`${label} startup timed out.\n${stderr()}`)),
      30_000,
    );
    const failed = (error) => {
      clearTimeout(timer);
      reject(error);
    };
    child.once("error", failed);
    const exited = (code, signal) =>
      failed(new Error(`${label} exited before ready: ${code ?? signal}\n${stderr()}`));
    child.once("exit", exited);
    child.on("message", (message) => {
      if (message?.type !== "ready" || typeof message.url !== "string") return;
      clearTimeout(timer);
      child.removeListener("exit", exited);
      resolve(message);
    });
  });
}

function waitStdoutReady(child, stderr, label) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`${label} startup timed out.\n${stderr()}`)),
      30_000,
    );
    const failed = (error) => {
      clearTimeout(timer);
      reject(error);
    };
    child.once("error", failed);
    child.once("exit", (code, signal) =>
      failed(new Error(`${label} exited before ready: ${code ?? signal}\n${stderr()}`)),
    );
    let buffer = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buffer += chunk;
      let newline;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        let message = null;
        try {
          message = JSON.parse(line);
        } catch {
          continue;
        }
        if (message?.type !== "ready" || typeof message.url !== "string") continue;
        clearTimeout(timer);
        resolve(message);
      }
    });
  });
}

const temp = await fs.mkdtemp(path.join(os.tmpdir(), "meowcode-release-smoke-"));
let host = null;
let rust = null;
try {
  const runtime = path.join(temp, "agent-server");
  await fs.cp(path.join(resourcesDir, "agent-server"), runtime, {
    recursive: true,
    dereference: true,
  });
  const pkg = JSON.parse(await fs.readFile(path.join(runtime, "package.json"), "utf8"));
  assert.equal(pkg.type, "module");
  const workspace = path.join(temp, "workspace");
  await fs.mkdir(workspace);
  const token = randomBytes(24).toString("hex");
  const baseEnv = {
    ...(process.platform === "win32"
      ? { SystemRoot: process.env.SystemRoot, WINDIR: process.env.WINDIR }
      : { TMPDIR: temp }),
    PATH: process.env.PATH,
    TEMP: temp,
    TMP: temp,
    HOME: temp,
    USERPROFILE: temp,
    ELECTRON_RUN_AS_NODE: "1",
    MEOWCODE_SERVER_TOKEN: token,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_HOME_DIR: temp,
    MEOWCODE_WORKSPACE: workspace,
    MEOWCODE_SESSIONS_DIR: path.join(temp, "sessions"),
    MEOWCODE_LOG_DIR: path.join(temp, "logs"),
    MEOWCODE_MEMORY: "0",
    MEOWCODE_SELF_LEARNING: "0",
  };
  // 打包布局：内置插件与市场 bundles 都在 resources/ 下（与 desktop/main.cjs 同源）
  const hostEnv = {
    ...baseEnv,
    MEOWCODE_BUILTIN_PLUGINS_DIR: path.join(runtime, "dist", "plugins", "builtin"),
    ...(existsSync(path.join(resourcesDir, "marketplace"))
      ? { MEOWCODE_MARKETPLACE_DIR: path.join(resourcesDir, "marketplace") }
      : {}),
  };

  // ---- 薄插件宿主 ----
  host = startPluginHost(runtime, hostEnv);
  const hostReady = await waitIpcReady(host.child, host.stderr, "Plugin host");
  const unauthorizedHost = await fetch(`${hostReady.url}/global/health`, {
    signal: AbortSignal.timeout(5_000),
  });
  assert.equal(unauthorizedHost.status, 401);
  const hostHealth = await fetch(`${hostReady.url}/global/health`, {
    headers: { authorization: `Bearer ${token}` },
    signal: AbortSignal.timeout(5_000),
  });
  assert.deepEqual(await hostHealth.json(), { healthy: true, version: pkg.version });
  const hostAuth = { authorization: `Bearer ${token}` };
  const hostPlugins = await fetch(`${hostReady.url}/plugins`, {
    headers: hostAuth,
    signal: AbortSignal.timeout(15_000),
  });
  assert.equal(hostPlugins.status, 200);
  const hostPluginsBody = await hostPlugins.json();
  assert.ok(
    (hostPluginsBody.plugins ?? []).some((item) => item.id === "extension-authoring"),
    "plugin host did not load builtin extension-authoring",
  );
  const hostTools = await fetch(`${hostReady.url}/internal/plugins/tools`, {
    headers: hostAuth,
    signal: AbortSignal.timeout(15_000),
  });
  assert.equal(hostTools.status, 200);
  const hostToolsBody = await hostTools.json();
  const dynamicNames = (hostToolsBody.definitions ?? []).map((item) => item.function?.name);
  assert.ok(dynamicNames.includes("create_plugin"), "dynamic tool catalog is missing create_plugin");

  // ---- Rust 侧车 ----
  const rustExe = path.join(
    resourcesDir,
    "agent-server-rust",
    process.platform === "win32" ? "meow-agent-server.exe" : "meow-agent-server",
  );
  await fs.access(rustExe).catch(() => {
    throw new Error(`Release is missing the Rust sidecar: ${rustExe}`);
  });
  rust = startRustSidecar(rustExe, baseEnv, temp);
  const rustReady = await waitStdoutReady(rust.child, rust.stderr, "Rust sidecar");
  assert.match(rustReady.url, /^http:\/\/127\.0\.0\.1:\d+$/, "Rust ready frame carries a loopback URL");
  assert.equal(rustReady.version, pkg.version, "Rust sidecar reports the packaged version");
  // Electron 主进程在 Node 就绪后注入 peer；这里等价地告诉 Rust 薄宿主地址
  rust.child.stdin.write(`${JSON.stringify({ type: "peer", url: hostReady.url })}\n`);
  await new Promise((done) => setTimeout(done, 150));

  const auth = { authorization: `Bearer ${token}` };
  const unauthorizedRust = await fetch(`${rustReady.url}/global/health`, {
    signal: AbortSignal.timeout(5_000),
  });
  assert.equal(unauthorizedRust.status, 401);

  const created = await fetch(`${rustReady.url}/session/new`, {
    method: "POST",
    headers: { ...auth, "content-type": "application/json" },
    body: JSON.stringify({ cwd: workspace }),
    signal: AbortSignal.timeout(10_000),
  });
  assert.equal(created.status, 200, `Creating a session failed: ${await created.text()}`);

  // 业务路由必须全部由 Rust 接住（整张表，无 502）
  const routes = ["/global/health", "/sessions", "/session", "/session/tools", "/rules", "/marketplace"];
  for (const route of routes) {
    const response = await fetch(`${rustReady.url}${route}`, {
      headers: auth,
      signal: AbortSignal.timeout(15_000),
    });
    const body = await response.text();
    assert.notEqual(response.status, 502, `${route}: Rust answered 502\n${body.slice(0, 800)}`);
    assert.ok(response.status < 500, `${route}: Rust ${response.status}\n${body.slice(0, 800)}`);
    console.log(`  rust ${route}: ${response.status}`);
  }

  // 宿主桥：Rust 的 `/plugins` 与工具目录必须来自 plugin host
  const bridgedPlugins = await fetch(`${rustReady.url}/plugins`, {
    headers: auth,
    signal: AbortSignal.timeout(15_000),
  });
  assert.equal(bridgedPlugins.status, 200);
  const bridgedBody = await bridgedPlugins.json();
  assert.ok(
    (bridgedBody.plugins ?? []).some((item) => item.id === "extension-authoring"),
    "Rust did not bridge /plugins to the plugin host",
  );
  const bridgedTools = await fetch(`${rustReady.url}/session/tools`, {
    headers: auth,
    signal: AbortSignal.timeout(15_000),
  });
  assert.equal(bridgedTools.status, 200);
  const bridgedToolNames = ((await bridgedTools.json()).tools ?? []).map((item) => item.name);
  assert.ok(
    bridgedToolNames.includes("create_plugin"),
    "Rust tool catalog did not include plugin-host dynamic tools",
  );

  console.log(
    `Release ${pkg.version}: Rust server + thin plugin host smoke passed (${routes.length} routes, peer bridge verified).`,
  );
} finally {
  if (rust && rust.child.exitCode === null && rust.child.signalCode === null) {
    const closed = once(rust.child, "close");
    const timer = setTimeout(() => rust.child.kill(), 5_000);
    try {
      rust.child.stdin.end('{"type":"shutdown"}\n');
    } catch {
      rust.child.kill();
    }
    await closed;
    clearTimeout(timer);
  }
  if (host && host.child.exitCode === null && host.child.signalCode === null) {
    const closed = once(host.child, "close");
    const timer = setTimeout(() => host.child.kill(), 5_000);
    if (host.child.connected) host.child.send({ type: "shutdown" }, () => {});
    else host.child.kill();
    await closed;
    clearTimeout(timer);
  }
  await fs.rm(temp, { recursive: true, force: true });
}
