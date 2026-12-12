/**
 * Godot 工程 / .NET SDK / Godot .NET 编辑器探测（纯 CJS，可单测，不依赖 electron）。
 *
 * Godot-MCP 的硬前提：Godot 4.3+ 的 .NET 版编辑器、.NET 8/10 SDK、工程已有
 * C# solution（addon 是 C# 源码，要编译进工程程序集）。这里只做检测与结构化结果，
 * 不改任何文件；安装/配置由 install.cjs 负责。
 */
const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

/** 解析 project.godot 的关键字段（INI 子集：只认 config_version 与 config/features）。 */
function parseProjectGodot(text) {
  let configVersion = 0;
  let features = [];
  for (const raw of String(text ?? "").split(/\r?\n/)) {
    const line = raw.trim();
    if (!line || line.startsWith(";") || line.startsWith("#")) continue;
    if (line.startsWith("config_version=")) {
      configVersion = Number(line.slice("config_version=".length)) || 0;
      continue;
    }
    if (line.startsWith("config/features=")) {
      const value = line.slice("config/features=".length).trim();
      features = [...value.matchAll(/"([^"]*)"/g)].map((match) => match[1]);
    }
  }
  return { configVersion, features };
}

function findFirst(dir, predicate) {
  let entries;
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return "";
  }
  for (const entry of entries) {
    if (!entry.isFile()) continue;
    if (predicate(entry.name)) return path.join(dir, entry.name);
  }
  return "";
}

function readAddonVersion(projectDir) {
  try {
    const text = fs.readFileSync(
      path.join(projectDir, "addons", "godot_mcp", "plugin.cfg"),
      "utf8",
    );
    const match = /version\s*=\s*"([^"]+)"/.exec(text);
    return match ? match[1] : "";
  } catch {
    return "";
  }
}

/**
 * 检测一个目录是否是 Godot 4.3+ .NET 工程。
 * 返回结构化结果，缺项由调用方转成可操作文案。
 */
function detectProject(projectDir) {
  const dir = path.resolve(String(projectDir || ""));
  const projectFile = path.join(dir, "project.godot");
  let text = "";
  try {
    text = fs.readFileSync(projectFile, "utf8");
  } catch {
    return {
      path: dir,
      exists: false,
      isGodot4: false,
      isDotnet: false,
      configVersion: 0,
      version: "",
      hasCsproj: false,
      hasSln: false,
      hasAddon: false,
      addonVersion: "",
      csprojPath: "",
      slnPath: "",
      errors: ["project.godot not found"],
    };
  }
  const { configVersion, features } = parseProjectGodot(text);
  const isGodot4 = configVersion >= 5;
  const version = features.find((item) => /^\d+\.\d+/.test(item)) ?? "";
  const csprojPath = findFirst(dir, (name) => name.toLowerCase().endsWith(".csproj"));
  const slnPath = findFirst(dir, (name) => name.toLowerCase().endsWith(".sln"));
  const hasAddon = fs.existsSync(path.join(dir, "addons", "godot_mcp", "plugin.cfg"));
  const errors = [];
  if (!isGodot4) errors.push("Godot 3 projects are not supported (need 4.3+).");
  const isDotnet = features.includes("C#") || Boolean(csprojPath);
  if (!isDotnet) errors.push("This is not a Godot .NET project (C# support missing).");
  if (!csprojPath && !slnPath) {
    errors.push(
      "No C# solution in this project. In Godot use Project → Tools → C# → Create C# solution first.",
    );
  }
  return {
    path: dir,
    exists: true,
    isGodot4,
    isDotnet,
    configVersion,
    version,
    hasCsproj: Boolean(csprojPath),
    hasSln: Boolean(slnPath),
    hasAddon,
    addonVersion: hasAddon ? readAddonVersion(dir) : "",
    csprojPath,
    slnPath,
    errors,
  };
}

/** `dotnet --list-sdks`：返回主版本号数组（去重、降序）。 */
function dotnetSdks(options = {}) {
  const exec = options.spawnSync ?? spawnSync;
  try {
    const result = exec("dotnet", ["--list-sdks"], {
      encoding: "utf8",
      timeout: 8000,
      windowsHide: true,
    });
    if (result.status !== 0) return [];
    const majors = new Set();
    for (const line of String(result.stdout ?? "").split(/\r?\n/)) {
      const match = /^(\d+)\./.exec(line.trim());
      if (match) majors.add(Number(match[1]));
    }
    return [...majors].sort((a, b) => b - a);
  } catch {
    return [];
  }
}

function dotnetReady(sdks) {
  return sdks.some((major) => major >= 8);
}

/** 编辑器是否 .NET 版：文件名带 mono，或同级有 GodotSharp 目录。 */
function looksDotnetEditor(editorPath) {
  if (!editorPath) return false;
  if (/mono/i.test(path.basename(editorPath))) return true;
  return fs.existsSync(path.join(path.dirname(editorPath), "GodotSharp"));
}

function scanDirForGodot(dir) {
  let entries;
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return "";
  }
  const candidates = entries
    .filter((entry) => entry.isFile() && /^godot.*\.exe$/i.test(entry.name))
    .map((entry) => path.join(dir, entry.name))
    .sort()
    .reverse();
  return candidates.find((file) => /mono/i.test(path.basename(file))) ?? candidates[0] ?? "";
}

/** 常见安装位置（Windows 为主；macOS/Linux 先用 PATH）。 */
function godotEditorCandidates(env = process.env, platform = process.platform) {
  const candidates = [];
  if (env.MEOWCODE_GODOT) candidates.push(env.MEOWCODE_GODOT);
  if (platform === "win32") {
    const roots = [
      env.ProgramFiles,
      env["ProgramFiles(x86)"],
      env.LOCALAPPDATA ? path.join(env.LOCALAPPDATA, "Programs") : "",
      env.USERPROFILE ? path.join(env.USERPROFILE, "Downloads") : "",
    ].filter(Boolean);
    for (const root of roots) {
      for (const dir of ["Godot", "Godot Engine", "Godot_v4"]) {
        const found = scanDirForGodot(path.join(root, dir));
        if (found) candidates.push(found);
      }
    }
  }
  return candidates;
}

/** 从 PATH / where / 常见目录找 Godot 编辑器，并判断是否 .NET 版。 */
function findGodotEditor(options = {}) {
  const env = options.env ?? process.env;
  const platform = options.platform ?? process.platform;
  const exec = options.spawnSync ?? spawnSync;
  const fromEnv = String(env.MEOWCODE_GODOT ?? "").trim();
  if (fromEnv && fs.existsSync(fromEnv)) {
    return { path: fromEnv, isDotnet: looksDotnetEditor(fromEnv), source: "env" };
  }
  try {
    const command = platform === "win32" ? "where" : "which";
    const result = exec(command, ["godot"], { encoding: "utf8", timeout: 5000, windowsHide: true });
    if (result.status === 0) {
      const first = String(result.stdout ?? "")
        .split(/\r?\n/)
        .map((line) => line.trim())
        .find(Boolean);
      if (first && fs.existsSync(first)) {
        return { path: first, isDotnet: looksDotnetEditor(first), source: "path" };
      }
    }
  } catch {
    // 继续找常见目录
  }
  const found = godotEditorCandidates(env, platform).find((candidate) => fs.existsSync(candidate));
  if (found) {
    return { path: found, isDotnet: looksDotnetEditor(found), source: "common" };
  }
  return { path: "", isDotnet: false, source: "" };
}

module.exports = {
  parseProjectGodot,
  detectProject,
  dotnetSdks,
  dotnetReady,
  findGodotEditor,
  looksDotnetEditor,
};
