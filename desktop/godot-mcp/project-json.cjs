/**
 * `<project>/.ai-game-dev/project.json` 的 portOverride 写入（上游插件的端口基准）。
 * 只改这一两个字段，保留其余内容；写前备份，原子写。
 */
const fs = require("node:fs");
const path = require("node:path");

function readJson(file) {
  try {
    return JSON.parse(fs.readFileSync(file, "utf8"));
  } catch {
    return {};
  }
}

function writeJsonAtomic(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const temp = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(temp, `${JSON.stringify(value, null, 2)}\n`, "utf8");
  fs.renameSync(temp, file);
}

function backupFile(file, backupRoot) {
  if (!fs.existsSync(file)) return "";
  const stamp = new Date().toISOString().replace(/[:.]/g, "-");
  const target = path.join(backupRoot, stamp, path.relative(path.dirname(path.dirname(file)), file));
  fs.mkdirSync(path.dirname(target), { recursive: true });
  fs.copyFileSync(file, target);
  return target;
}

function ensureProjectJson(projectDir, port, options = {}) {
  const file = path.join(projectDir, ".ai-game-dev", "project.json");
  const backup = options.backup === false ? "" : backupFile(file, path.join(projectDir, ".meowcode", "backups"));
  const current = readJson(file);
  const next = { ...current, portOverride: Number(port) };
  writeJsonAtomic(file, next);
  return { file, backup, value: next };
}

function removeProjectPortOverride(projectDir, options = {}) {
  const file = path.join(projectDir, ".ai-game-dev", "project.json");
  if (!fs.existsSync(file)) return { file, removed: false, backup: "" };
  const backup = options.backup === false ? "" : backupFile(file, path.join(projectDir, ".meowcode", "backups"));
  const current = readJson(file);
  if (!("portOverride" in current)) return { file, removed: false, backup };
  delete current.portOverride;
  if (Object.keys(current).length === 0) {
    fs.rmSync(file, { force: true });
  } else {
    writeJsonAtomic(file, current);
  }
  return { file, removed: true, backup };
}

module.exports = { ensureProjectJson, removeProjectPortOverride, readJson, writeJsonAtomic };
