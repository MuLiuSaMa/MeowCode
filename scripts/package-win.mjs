#!/usr/bin/env node
/**
 * electron-builder 打包入口（Windows）。
 *
 * 直接调 electron-builder 时，它的 electron 发行包 staging 是固定路径
 * `desktop/release/win-unpacked.tmp`：解压完先删旧 `win-unpacked`，再把整个目录 rename 过去。
 * 只要有任何进程（实时扫描、残留的构建进程、Explorer）短暂持有里面某个文件，
 * rename 就会连续报 EPERM，退化成 copy+delete 后又会在同一个文件上报 EBUSY。
 * 这个入口做三件事：
 *   1. 打包锁：两个 `pnpm package` 同时跑会互相删 staging，直接串行化；
 *   2. 开跑前先清 `win-unpacked` / `win-unpacked.tmp`，带退避重试，失败时用 Restart Manager 报出占用进程；
 *   3. electron-builder 因 staging 文件被占用失败时，清理后自动重试（最多 3 次）。
 * 其余参数原样透传给 electron-builder（例如 --config electron-builder.msix.config.cjs）。
 */
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import fsp from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const desktop = path.join(root, "desktop");
const release = path.join(desktop, "release");
const scratch = path.join(root, ".tmp");
const lockPath = path.join(scratch, "package-win.lock");
const logPath = path.join(scratch, "package-win.log");
const builderCli = path.join(desktop, "node_modules", "electron-builder", "cli.js");
const holderScript = path.join(root, "scripts", "lib", "file-holders.ps1");

const STAGING = ["win-unpacked", "win-unpacked.tmp", "win-unpacked.tmp.lock"];
const LIKELY_FILES = [
  "win-unpacked.tmp/resources/default_app.asar",
  "win-unpacked.tmp/electron.exe",
  "win-unpacked/resources/default_app.asar",
  "win-unpacked/MeowCode.exe",
  "win-unpacked/resources/app.asar",
];
const TRANSIENT = new Set(["EBUSY", "EPERM", "EACCES", "ENOTEMPTY", "EMFILE"]);
const MAX_ATTEMPTS = 3;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const relative = (target) => path.relative(root, target) || ".";

function log(line) {
  const text = `[package-win] ${line}`;
  console.log(text);
  fs.appendFileSync(logPath, `${new Date().toISOString()} ${text}\n`);
}

let ownsLock = false;

function isAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === "EPERM";
  }
}

async function acquireLock() {
  await fsp.mkdir(scratch, { recursive: true });
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      const handle = await fsp.open(lockPath, "wx");
      await handle.writeFile(JSON.stringify({ pid: process.pid, startedAt: new Date().toISOString(), args: process.argv.slice(2) }));
      await handle.close();
      ownsLock = true;
      return;
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
      const holder = await fsp
        .readFile(lockPath, "utf8")
        .then((text) => JSON.parse(text))
        .catch(() => null);
      if (holder && isAlive(holder.pid)) {
        throw new Error(
          `另一个打包进程正在运行（pid=${holder.pid}，开始于 ${holder.startedAt}）。` +
            `两个构建共用 desktop/release 的 staging 目录，会互相删文件；等它结束或结束该进程后重试。`,
        );
      }
      await fsp.rm(lockPath, { force: true });
    }
  }
  throw new Error(`无法获取打包锁 ${lockPath}（另一个进程持续占用）`);
}

function releaseLock() {
  if (!ownsLock) return;
  ownsLock = false;
  try {
    fs.rmSync(lockPath, { force: true });
  } catch {
    /* 锁文件清理失败不影响构建结果 */
  }
}

async function removeWithRetry(target) {
  for (let attempt = 1; ; attempt += 1) {
    try {
      await fsp.rm(target, { recursive: true, force: true });
      return;
    } catch (error) {
      if (!TRANSIENT.has(error.code) || attempt >= 10) throw error;
      const delay = Math.min(250 * 2 ** (attempt - 1), 4_000);
      log(`清理 ${relative(target)} 遇到 ${error.code}，${attempt}/10 次重试`);
      await sleep(delay);
    }
  }
}

function findHolders(blockingPath) {
  const targets = [];
  if (blockingPath && fs.existsSync(blockingPath)) targets.push(blockingPath);
  for (const candidate of LIKELY_FILES) {
    const file = path.join(release, candidate);
    if (fs.existsSync(file) && !targets.includes(file)) targets.push(file);
  }
  if (targets.length === 0 || !fs.existsSync(holderScript)) return [];
  const listFile = path.join(scratch, "staging-holders.txt");
  try {
    fs.writeFileSync(listFile, targets.join("\n"));
    return execFileSync("powershell", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", holderScript, "-ListFile", listFile], {
      encoding: "utf8",
      timeout: 90_000,
    })
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean);
  } catch (error) {
    const detail = `${error.stderr ?? ""}`.trim().split(/\r?\n/)[0] || error.message.split("\n")[0];
    return [`（占用进程查询失败：${detail}）`];
  }
}

async function cleanStaging() {
  for (const name of STAGING) {
    const target = path.join(release, name);
    try {
      await removeWithRetry(target);
    } catch (error) {
      const holders = findHolders(path.join(target, "resources", "default_app.asar"));
      const detail = holders.length
        ? `占用进程：\n${holders.map((holder) => `  pid=${holder.split("\t")[0]} ${holder.split("\t")[1] ?? ""}`).join("\n")}`
        : "未能定位占用进程（可能是系统扫描/索引服务，稍后重试）";
      throw new Error(`无法清理打包 staging 目录 ${relative(target)}（${error.code}）。${detail}`);
    }
  }
}

function runBuilder(args) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [builderCli, ...args], {
      cwd: desktop,
      stdio: ["ignore", "pipe", "pipe"],
      env: process.env,
    });
    let output = "";
    const collect = (stream, sink) =>
      stream.on("data", (chunk) => {
        const text = chunk.toString();
        output = (output + text).slice(-65_536);
        sink.write(text);
      });
    collect(child.stdout, process.stdout);
    collect(child.stderr, process.stderr);
    child.on("error", (error) => resolve({ code: 1, output: `${output}${error.message}` }));
    child.on("close", (code) => resolve({ code: code ?? 1, output }));
  });
}

const args = process.argv.slice(2);

fs.mkdirSync(scratch, { recursive: true });
fs.writeFileSync(logPath, "");
process.on("exit", releaseLock);
process.on("SIGINT", () => {
  releaseLock();
  process.exit(130);
});

try {
  await acquireLock();
  for (let attempt = 1; attempt <= MAX_ATTEMPTS; attempt += 1) {
    log(`第 ${attempt}/${MAX_ATTEMPTS} 次：清理 staging 后启动 electron-builder`);
    await cleanStaging();
    const result = await runBuilder(args);
    if (result.code === 0) {
      log("electron-builder 完成");
      break;
    }
    const blocking = /(?:EBUSY|EPERM)[^\n]*?'([^']+)'/.exec(result.output)?.[1];
    const stagingFailure = /(?:EBUSY|EPERM)/.test(result.output) && /win-unpacked/.test(result.output);
    if (!stagingFailure || attempt === MAX_ATTEMPTS) {
      const holders = findHolders(blocking);
      if (holders.length) log(`占用进程：\n${holders.join("\n")}`);
      log(`electron-builder 失败（exit ${result.code}），日志见 ${relative(logPath)}`);
      process.exitCode = result.code;
      break;
    }
    const holders = findHolders(blocking);
    if (holders.length) log(`占用进程：\n${holders.join("\n")}`);
    log(`staging 文件被占用（${blocking ?? "EBUSY/EPERM"}），清理后重试`);
    await sleep(2_000);
  }
} catch (error) {
  log(error instanceof Error ? error.message : String(error));
  process.exitCode = 1;
} finally {
  releaseLock();
}
