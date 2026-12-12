/**
 * 官方 godot-cli 的定位与调用。
 *
 * 解析顺序：MEOWCODE_GODOT_CLI（入口 js 或包目录）→ 随包 resources/godot-cli →
 * 开发态 node_modules/godot-cli → 明确报错（附 npx 命令），不静默依赖系统 Node。
 * 运行一律用 Electron 自带 Node（ELECTRON_RUN_AS_NODE=1），满足上游 Node ≥22.14。
 */
const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");

function resolveCliEntry(options = {}) {
  const resourcesPath = options.resourcesPath ?? process.resourcesPath ?? "";
  const candidates = [];
  const override = String(
    options.env?.MEOWCODE_GODOT_CLI ?? process.env.MEOWCODE_GODOT_CLI ?? "",
  ).trim();
  if (override) candidates.push(override);
  if (resourcesPath) {
    candidates.push(path.join(resourcesPath, "godot-cli", "bin", "godot-cli.js"));
    candidates.push(path.join(resourcesPath, "godot-cli"));
    // 随 agent-server 的 pnpm deploy 产物一起打包（root dependencies 里的 godot-cli）
    candidates.push(
      path.join(resourcesPath, "agent-server", "node_modules", "godot-cli", "bin", "godot-cli.js"),
    );
  }
  if (options.devRoot) {
    candidates.push(
      path.join(options.devRoot, "node_modules", "godot-cli", "bin", "godot-cli.js"),
    );
  }
  for (const candidate of candidates) {
    if (!candidate) continue;
    try {
      const stat = fs.statSync(candidate);
      if (stat.isDirectory()) {
        const entry = path.join(candidate, "bin", "godot-cli.js");
        if (fs.existsSync(entry)) return entry;
        continue;
      }
      if (stat.isFile()) return candidate;
    } catch {
      // 继续下一个候选
    }
  }
  return "";
}

// godot-cli 的彩色输出在管道下仍会带 ANSI 序列：日志面板要去掉。
// eslint-disable-next-line no-control-regex -- ESC 是 ANSI 序列的一部分，必须匹配
const ANSI_CSI = new RegExp("\\u001b\\[[0-?]*[ -/]*[@-~]", "g");
// eslint-disable-next-line no-control-regex -- ESC/BEL 是 OSC 序列的一部分
const ANSI_OSC = new RegExp("\\u001b\\][^\\u0007]*(?:\\u0007|\\u001b\\\\)", "g");

function redact(text, secrets = []) {
  let output = String(text ?? "");
  for (const secret of secrets) {
    if (!secret) continue;
    output = output.split(secret).join("<redacted>");
  }
  return output
    .replace(ANSI_CSI, "")
    .replace(ANSI_OSC, "")
    .replace(/(Bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1<redacted>");
}

// commander 会自动把 process.versions.electron 当成「打包后的 Electron」只切掉 1 个 argv，
// 而 ELECTRON_RUN_AS_NODE 下 argv[1] 仍是脚本路径，子命令会被当成多余参数。
// 用 -e 引导并隐藏 electron，让 commander 按 eval 规则切 argv。
const BOOTSTRAP =
  "delete process.versions.electron; import(require('node:url').pathToFileURL(process.env.MEOWCODE_GODOT_CLI_ENTRY).href)";

/** 运行 godot-cli；逐块回调日志（已脱敏）。 */
function runCli(entry, args, options = {}) {
  return new Promise((resolve) => {
    if (!entry) {
      resolve({
        ok: false,
        code: -1,
        output:
          "godot-cli not found. Set MEOWCODE_GODOT_CLI or run: npx godot-cli@0.45.1 <command>",
      });
      return;
    }
    const secrets = options.secrets ?? [];
    const child = spawn(process.execPath, ["-e", BOOTSTRAP, ...args], {
      cwd: options.cwd,
      env: {
        ...process.env,
        ...options.env,
        ELECTRON_RUN_AS_NODE: "1",
        MEOWCODE_GODOT_CLI_ENTRY: entry,
      },
      windowsHide: true,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let output = "";
    const onData = (chunk) => {
      const text = redact(chunk.toString("utf8"), secrets);
      output += text;
      options.onLog?.(text);
    };
    child.stdout.on("data", onData);
    child.stderr.on("data", onData);
    const abort = () => {
      try {
        child.kill();
      } catch {
        // 已退出
      }
    };
    options.signal?.addEventListener?.("abort", abort, { once: true });
    child.on("error", (error) => {
      options.signal?.removeEventListener?.("abort", abort);
      resolve({ ok: false, code: -1, output: `${output}\n${error.message}` });
    });
    child.on("close", (code) => {
      options.signal?.removeEventListener?.("abort", abort);
      resolve({ ok: code === 0, code: code ?? -1, output });
    });
  });
}

module.exports = { resolveCliEntry, runCli, redact };
