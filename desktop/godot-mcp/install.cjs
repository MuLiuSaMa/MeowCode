/**
 * Godot-MCP 一键安装的编排（状态展示在渲染层，这里只做步骤与副作用）。
 *
 * 安全边界：只改当前 Godot 工程与 MeowCode 自己的 mcp.json/凭据；token 只进 env 与
 * 加密设置；MCP 条目 trust:false；不写非 loopback URL。
 */
const { spawn } = require("node:child_process");
const path = require("node:path");
const { detectProject, dotnetSdks, dotnetReady, findGodotEditor } = require("./detect.cjs");
const { pickFreePort } = require("./port.cjs");
const { ensureProjectJson, removeProjectPortOverride } = require("./project-json.cjs");
const {
  TOKEN_ENV,
  serverIdFor,
  buildServerConfig,
  mcpConfigPath,
  upsertMcpServer,
  removeMcpServer,
  generateToken,
} = require("./config.cjs");
const { resolveCliEntry, runCli, redact } = require("./cli.cjs");

function checksFor(projectDir, options = {}) {
  const project = detectProject(projectDir);
  const sdks = dotnetSdks(options);
  const editor = findGodotEditor(options);
  return {
    project,
    sdks,
    dotnetReady: dotnetReady(sdks),
    editor,
    ready:
      project.exists &&
      project.isGodot4 &&
      project.isDotnet &&
      (project.hasCsproj || project.hasSln) &&
      dotnetReady(sdks) &&
      Boolean(editor.path) &&
      editor.isDotnet,
  };
}

/**
 * 启动编辑器前先编译 C# 程序集：addon 是 C# 源码，首次未编译时 Godot 会
 * 「Unable to load addon script … Disabling the addon」，本地 server 就不会启动。
 * 与官方 godot-cli open 一致：dotnet build <根 csproj> -c Debug；无 csproj 跳过。
 */
function buildProject(projectDir, options = {}) {
  const project = options.project ?? detectProject(projectDir);
  const log = options.onLog ?? (() => {});
  const target = project.csprojPath || project.slnPath;
  if (!target) {
    return Promise.resolve({ ok: true, skipped: true, code: 0, output: "" });
  }
  const args = ["build", target, "--configuration", "Debug"];
  log(`Building C# assembly (${path.basename(target)}, Debug)...\n`);
  const runner = options.spawn ?? spawn;
  return new Promise((resolve) => {
    let child;
    try {
      child = runner(options.dotnetPath ?? "dotnet", args, {
        cwd: project.path,
        env: { ...process.env, ...options.env },
        windowsHide: true,
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (error) {
      resolve({ ok: false, code: -1, output: error.message });
      return;
    }
    let output = "";
    const onData = (chunk) => {
      const text = redact(String(chunk));
      output += text;
      log(text);
    };
    child.stdout?.on("data", onData);
    child.stderr?.on("data", onData);
    const timer = setTimeout(() => {
      try {
        child.kill();
      } catch {
        // 已退出
      }
    }, options.timeoutMs ?? 600_000);
    const finish = (result) => {
      clearTimeout(timer);
      resolve(result);
    };
    child.on("error", (error) => finish({ ok: false, code: -1, output: `${output}${error.message}` }));
    child.on("close", (code) => finish({ ok: code === 0, code: code ?? -1, output }));
  });
}

function missingChecks(checks, labels) {
  const missing = [];
  if (!checks.project.exists) missing.push(labels.project);
  if (checks.project.exists && !checks.project.isGodot4) missing.push(labels.godot4);
  if (checks.project.exists && !checks.project.isDotnet) missing.push(labels.dotnetProject);
  if (checks.project.exists && !checks.project.hasCsproj && !checks.project.hasSln) {
    missing.push(labels.csharpSolution);
  }
  if (!checks.dotnetReady) missing.push(labels.dotnetSdk);
  if (!checks.editor.path) missing.push(labels.godotEditor);
  if (checks.editor.path && !checks.editor.isDotnet) missing.push(labels.godotDotnetEditor);
  return missing;
}

/**
 * 执行安装：install addon → 端口/令牌 → project.json → mcp.json。
 * 返回 { serverId, port, token, tokenEnv, mcpFile, projectJson }；调用方负责加密存 token
 * 与触发 MCP 重载。CLI/探测可注入，便于单测。
 */
async function installGodotMcp(projectDir, options = {}) {
  const log = options.onLog ?? (() => {});
  const labels = options.labels ?? {};
  const checks = checksFor(projectDir, options);
  const missing = missingChecks(checks, {
    project: "project.godot",
    godot4: "Godot 4.3+",
    dotnetProject: "Godot .NET project (C#)",
    csharpSolution: "C# solution",
    dotnetSdk: ".NET SDK 8/10",
    godotEditor: "Godot editor",
    godotDotnetEditor: "Godot .NET editor",
    ...labels,
  });
  if (missing.length) {
    const error = new Error(`Missing prerequisites: ${missing.join(", ")}`);
    error.code = "prerequisites";
    error.checks = checks;
    throw error;
  }

  const entry =
    options.cliEntry ??
    resolveCliEntry({
      resourcesPath: options.resourcesPath,
      devRoot: options.devRoot,
      env: options.env,
    });
  const runner = options.runCli ?? runCli;
  log("Installing Godot-MCP addon...\n");
  const addon = await runner(entry, ["install-plugin", checks.project.path], {
    cwd: checks.project.path,
    onLog: log,
    signal: options.signal,
    env: options.env,
  });
  if (!addon.ok) {
    const error = new Error(`godot-cli install-plugin failed (${addon.code})`);
    error.code = "install-addon";
    error.output = addon.output;
    throw error;
  }

  const port = options.port ?? (await (options.pickPort ?? pickFreePort)());
  const token = options.token ?? generateToken();
  const projectJson = ensureProjectJson(checks.project.path, port);
  const serverId = serverIdFor(checks.project.path);
  const mcpFile = mcpConfigPath(options.homeDir);
  upsertMcpServer(mcpFile, serverId, buildServerConfig(port));
  log(`MCP entry written: ${serverId} -> ${buildServerConfig(port).url}\n`);
  return {
    serverId,
    port,
    token,
    tokenEnv: TOKEN_ENV,
    mcpFile,
    projectJson,
    projectPath: checks.project.path,
  };
}

/**
 * 启动 Godot 编辑器（Custom 模式 + 强制 token + 自动拉本地 server）。
 *
 * 直接 spawn 检测到的 .NET 编辑器：`godot-cli open` 会等编辑器/构建结束，用 IPC 调它
 * 会把向导挂住；这里只要把带 env 的编辑器进程拉起来，连接状态由探针轮询。
 */
async function launchEditor(projectDir, connection, options = {}) {
  const editor = options.editor ?? findGodotEditor(options);
  if (!editor.path) {
    return { ok: false, code: "missing-editor", output: "Godot editor not found." };
  }
  const log = options.onLog ?? (() => {});
  const built = await (options.build ?? buildProject)(projectDir, {
    env: options.env,
    onLog: log,
    spawn: options.buildSpawn,
    dotnetPath: options.dotnetPath,
    timeoutMs: options.buildTimeoutMs,
  });
  if (!built.ok) {
    return {
      ok: false,
      code: "build-failed",
      output: String(built.output ?? "").slice(-4000),
      message: `dotnet build failed (${built.code})`,
    };
  }
  const env = {
    ...process.env,
    ...options.env,
    GODOT_MCP_CONNECTION_MODE: "Custom",
    GODOT_MCP_HOST: "http://127.0.0.1",
    GODOT_MCP_TOKEN: connection.token,
    GODOT_MCP_AUTH_OPTION: "Required",
    GODOT_MCP_START_SERVER: "1",
  };
  return new Promise((resolve) => {
    const child = spawn(editor.path, ["--path", projectDir, "--editor"], {
      cwd: projectDir,
      env,
      windowsHide: false,
      detached: true,
      stdio: "ignore",
    });
    child.once("error", (error) =>
      resolve({ ok: false, code: "spawn-failed", output: error.message }),
    );
    child.once("spawn", () => {
      child.unref();
      resolve({ ok: true, pid: child.pid, output: "" });
    });
  });
}

function uninstallGodotMcp(projectDir, serverId, options = {}) {
  const mcpFile = mcpConfigPath(options.homeDir);
  const removedEntry = removeMcpServer(mcpFile, serverId);
  const projectJson =
    options.keepPort === true ? null : removeProjectPortOverride(projectDir);
  let removedAddon = null;
  if (options.removeAddon) {
    const entry = resolveCliEntry({
      resourcesPath: options.resourcesPath,
      devRoot: options.devRoot,
    });
    removedAddon = (options.runCli ?? runCli)(entry, ["remove-plugin", projectDir], {
      cwd: projectDir,
      onLog: options.onLog,
      signal: options.signal,
    });
  }
  return { removedEntry, projectJson, removedAddon };
}

module.exports = {
  checksFor,
  missingChecks,
  buildProject,
  installGodotMcp,
  launchEditor,
  uninstallGodotMcp,
};
