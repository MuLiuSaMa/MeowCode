"use strict";

/**
 * macOS / 跨平台主进程辅助（纯 CJS，供 desktop/main.cjs 接入并便于单测）：
 *  - 登录 shell PATH 同步（解决从 Finder / Dock 启动 .app 时 PATH 缺少 Homebrew 等路径）
 *  - macOS 标准应用菜单（保障 Cmd+C/V/X/A/Z 可用，且遵循 devTools: false 不暴露开发者工具项）
 *  - 跨平台 SSH 可执行文件定位与终端命令拼装
 */
const { execFile } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const PATH_MARKER = "__MEOWCODE_PATH__";
const POSIX_LOGIN_SHELLS = new Set(["zsh", "bash", "sh", "dash", "ksh"]);
const DEFAULT_MACOS_PATHS = [
  "/opt/homebrew/bin",
  "/opt/homebrew/sbin",
  "/usr/local/bin",
  "/usr/local/sbin",
  "/usr/bin",
  "/bin",
  "/usr/sbin",
  "/sbin",
];

function isExecutableFileSync(filePath) {
  try {
    fs.accessSync(filePath, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function mergePathEntries(basePath, extraEntries, delimiter = path.delimiter) {
  const seen = new Set();
  const merged = [];
  const push = (entry) => {
    const raw = String(entry || "");
    if (/[\r\n\0]/.test(raw)) return;
    const trimmed = raw.trim();
    if (!trimmed || seen.has(trimmed)) return;
    seen.add(trimmed);
    merged.push(trimmed);
  };
  for (const part of String(basePath || "").split(delimiter)) push(part);
  for (const extra of extraEntries || []) push(extra);
  return merged.join(delimiter);
}

function pickLoginShell(env = process.env, isExecutable = isExecutableFileSync) {
  const userShell = String(env.SHELL || "").trim();
  if (
    userShell &&
    path.posix.isAbsolute(userShell) &&
    POSIX_LOGIN_SHELLS.has(path.posix.basename(userShell).toLowerCase()) &&
    isExecutable(userShell)
  ) {
    return userShell;
  }
  for (const candidate of ["/bin/zsh", "/bin/bash", "/bin/sh"]) {
    if (isExecutable(candidate)) return candidate;
  }
  return "/bin/sh";
}

function extractMarkedPath(stdout) {
  const text = String(stdout || "");
  const start = text.indexOf(PATH_MARKER);
  if (start === -1) return "";
  const end = text.indexOf(PATH_MARKER, start + PATH_MARKER.length);
  if (end === -1) return "";
  return text.slice(start + PATH_MARKER.length, end).trim();
}

/**
 * 异步读取 macOS 登录 shell 的 PATH 并合并系统常见工具目录（超时或异常时静默回退）。
 * 非 darwin 平台直接原样返回当前 PATH。
 */
function resolveLoginShellPath(options = {}) {
  const env = options.env || process.env;
  const platform = options.platform || process.platform;
  if (platform !== "darwin") return Promise.resolve(env.PATH || "");

  const execFileImpl = options.execFileImpl || execFile;
  const isExecutable = options.isExecutable || isExecutableFileSync;
  const timeoutMs = Number.isFinite(options.timeoutMs) ? options.timeoutMs : 1500;
  const shell = pickLoginShell(env, isExecutable);
  const command = `printf '${PATH_MARKER}%s${PATH_MARKER}' "$PATH"`;

  return new Promise((resolve) => {
    let settled = false;
    let child;
    const finish = (detected) => {
      if (settled) return;
      settled = true;
      clearTimeout(hardTimer);
      const merged = mergePathEntries(
        detected || env.PATH || "",
        [...String(env.PATH || "").split(":"), ...DEFAULT_MACOS_PATHS],
        ":",
      );
      resolve(merged);
    };
    // JS 侧硬超时兜底：防止用户登录 rc 派生持有 stdout 的子进程或忽略 SIGTERM 拖住启动
    const hardTimer = setTimeout(() => {
      try {
        child?.kill?.("SIGKILL");
      } catch {
        // 进程已退出
      }
      finish("");
    }, timeoutMs + 250);
    hardTimer.unref?.();

    try {
      child = execFileImpl(
        shell,
        ["-lc", command],
        {
          env: { ...env, TERM: "dumb" },
          timeout: timeoutMs,
          maxBuffer: 64 * 1024,
        },
        (error, stdout) => {
          finish(error ? "" : extractMarkedPath(stdout));
        },
      );
    } catch {
      finish("");
    }
  });
}

async function syncMacLoginShellPath(options = {}) {
  const env = options.env || process.env;
  const platform = options.platform || process.platform;
  if (platform !== "darwin") return env.PATH || "";
  const nextPath = await resolveLoginShellPath({ ...options, env, platform });
  if (nextPath) env.PATH = nextPath;
  return nextPath;
}

/** macOS 标准菜单：提供 App / Edit / Window 角色，保留 Cmd+C/V/X/A/Z，不暴露 DevTools。 */
function buildMacApplicationMenuTemplate(options = {}) {
  const productName = options.productName || "MeowCode";
  return [
    {
      label: productName,
      submenu: [
        { role: "about" },
        { type: "separator" },
        { role: "services" },
        { type: "separator" },
        { role: "hide" },
        { role: "hideOthers" },
        { role: "unhide" },
        { type: "separator" },
        { role: "quit" },
      ],
    },
    {
      label: "Edit",
      submenu: [
        { role: "undo" },
        { role: "redo" },
        { type: "separator" },
        { role: "cut" },
        { role: "copy" },
        { role: "paste" },
        { role: "pasteAndMatchStyle" },
        { role: "delete" },
        { role: "selectAll" },
      ],
    },
    {
      label: "Window",
      submenu: [
        { role: "minimize" },
        { role: "zoom" },
        { type: "separator" },
        { role: "front" },
        { role: "close" },
      ],
    },
  ];
}

/** 跨平台 ssh 可执行文件定位：Windows 沿用 System32/OpenSSH → PATH；POSIX 按 PATH → 常见路径。 */
function resolveSshBinary(options = {}) {
  const env = options.env || process.env;
  const platform = options.platform || process.platform;
  const existsSync = options.existsSync || fs.existsSync;
  const isExecutable = options.isExecutable || isExecutableFileSync;

  if (platform === "win32") {
    const systemRoot = env.SystemRoot ?? "C:\\Windows";
    const candidates = [path.win32.join(systemRoot, "System32", "OpenSSH", "ssh.exe")];
    for (const entry of String(env.PATH || "").split(";")) {
      const trimmed = entry.trim().replace(/^"|"$/g, "");
      if (trimmed) candidates.push(path.win32.join(trimmed, "ssh.exe"));
    }
    for (const candidate of candidates) {
      try {
        if (existsSync(candidate)) return candidate;
      } catch {
        // 继续找下一个
      }
    }
    return "ssh";
  }

  const candidates = [];
  for (const entry of String(env.PATH || "").split(":")) {
    const trimmed = entry.trim();
    if (trimmed) candidates.push(path.posix.join(trimmed, "ssh"));
  }
  candidates.push("/usr/bin/ssh", "/opt/homebrew/bin/ssh", "/usr/local/bin/ssh");
  for (const candidate of candidates) {
    try {
      if (isExecutable(candidate)) return candidate;
    } catch {
      // 继续找下一个
    }
  }
  return "ssh";
}

function quotePosixShellArg(value) {
  return `'${String(value).replace(/'/g, "'\\''")}'`;
}

/** 拼出终端可执行的 ssh 命令行：Windows 走 PowerShell，POSIX 走标准单引号转义。 */
function buildSshTerminalCommand(binary, fields, platform = process.platform) {
  if (platform === "win32") {
    const parts = [
      binary.includes("\\") || binary.includes(" ") ? `& '${binary}'` : binary,
      "-p",
      String(fields.port),
    ];
    if (fields.key) parts.push("-i", `'${fields.key}'`);
    parts.push(fields.target);
    return parts.join(" ");
  }
  const binaryArg = /[^A-Za-z0-9._/-]/.test(binary) ? quotePosixShellArg(binary) : binary;
  const targetArg = /[^A-Za-z0-9._:@/-]/.test(fields.target)
    ? quotePosixShellArg(fields.target)
    : fields.target;
  const parts = [binaryArg, "-p", String(fields.port)];
  if (fields.key) parts.push("-i", quotePosixShellArg(fields.key));
  parts.push(targetArg);
  return parts.join(" ");
}

module.exports = {
  DEFAULT_MACOS_PATHS,
  PATH_MARKER,
  buildMacApplicationMenuTemplate,
  buildSshTerminalCommand,
  extractMarkedPath,
  mergePathEntries,
  resolveLoginShellPath,
  resolveSshBinary,
  syncMacLoginShellPath,
};
