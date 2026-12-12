#!/usr/bin/env node
/**
 * agent server 资源基线：按桌面端的方式 fork dist/server/server.js，量
 * 「fork → ready」耗时，以及空闲 / 载入真实会话后的常驻内存。给性能决策当依据，
 * 不靠感觉。数字来自服务端自己的 process.memoryUsage()（经 IPC 回传，同 perf-monitor）。
 *
 * 用法（先 `pnpm build:agent`）：
 *   node scripts/agent-server-baseline.mjs [--seconds 30] [--electron]
 *        [--sessions-from <dir> --warm 5] [--json]
 *
 *  - 默认用当前 node 运行；`--electron` 改用 Electron 自带的 Node（ELECTRON_RUN_AS_NODE=1），
 *    与打包后的运行时一致。
 *  - 全程在临时目录里跑（独立的 HOME / 会话目录 / 工作区），不读写 ~/.meowcode。
 *  - `--sessions-from` 把该目录里最大的 N 个会话 JSONL 复制进临时会话目录并逐个打开，
 *    用来量「重会话」下的常驻内存。
 */
import { fork, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { copyFile, mkdir, mkdtemp, readdir, rm, stat } from "node:fs/promises";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const script = path.join(repoRoot, "dist", "server", "server.js");

function parseArgs(argv) {
  const options = { seconds: 30, electron: false, sessionsFrom: "", warm: 5, settle: 10, json: false };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--electron") options.electron = true;
    else if (arg === "--json") options.json = true;
    else if (arg === "--seconds") options.seconds = Number(argv[++index]);
    else if (arg === "--sessions-from") options.sessionsFrom = argv[++index];
    else if (arg === "--warm") options.warm = Number(argv[++index]);
    else if (arg === "--settle") options.settle = Number(argv[++index]);
    else throw new Error(`unknown argument: ${arg}`);
  }
  return options;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function log(options, ...parts) {
  if (!options.json) console.log(...parts);
}

/** 运行时：默认继承当前 node；--electron 用 Electron 自带的 Node。 */
function resolveExecPath(options) {
  if (!options.electron) return { execPath: process.execPath, label: `node ${process.version}` };
  if (process.versions.electron) {
    return {
      execPath: process.execPath,
      label: `electron-as-node (Electron ${process.versions.electron} / Node ${process.version})`,
    };
  }
  const require = createRequire(path.join(repoRoot, "desktop", "package.json"));
  const electronExe = require("electron");
  return { execPath: electronExe, label: `electron-as-node (${path.basename(electronExe)})` };
}

/** 不继承外层环境里的 MEOWCODE_*：量的是这台服务端本身，不是碰巧带进来的配置。 */
function buildEnv({ home, sessionsDir, workspace, worktreesDir }, token, asElectron) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    // os.homedir() 在 Windows 看 USERPROFILE；MEOWCODE_HOME_DIR 是服务端自己的入口
    MEOWCODE_HOME_DIR: home,
    USERPROFILE: home,
    HOME: home,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: token,
    MEOWCODE_SESSIONS_DIR: sessionsDir,
    MEOWCODE_WORKTREES_DIR: worktreesDir,
    MEOWCODE_WORKSPACE: workspace,
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_MARKETPLACE_DIR: "",
    // 与桌面端默认一致：电脑控制默认关闭
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
    ...(asElectron ? { ELECTRON_RUN_AS_NODE: "1" } : {}),
  };
}

function startServer(options, env, token) {
  const { execPath, label } = resolveExecPath(options);
  log(options, `runtime: ${label}`);
  const forkedAt = performance.now();
  const child = fork(script, [], {
    cwd: repoRoot,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
    execPath,
  });
  let stderrTail = [];
  let baseUrl = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    for (const line of chunk.split("\n")) {
      if (line.trim()) stderrTail.push(line);
      if (stderrTail.length > 40) stderrTail.shift();
    }
  });
  // stdout 只在 ready 行与 token 行有用，丢掉即可
  child.stdout.resume();

  const exited = new Promise((resolve) => {
    child.once("exit", (code, signal) => resolve({ code, signal }));
  });

  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error("server did not become ready within 20s")),
      20_000,
    );
    child.on("message", (message) => {
      if (message?.type !== "ready" || !message.url) return;
      clearTimeout(timer);
      baseUrl = message.url;
      resolve({ url: message.url, version: message.version, ms: performance.now() - forkedAt });
    });
    void exited.then(({ code, signal }) => {
      clearTimeout(timer);
      reject(new Error(`server exited before ready (${code ?? signal})`));
    });
  });

  function probe() {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        child.off("message", onMessage);
        reject(new Error("perf probe timed out"));
      }, 5_000);
      const onMessage = (message) => {
        if (message?.type !== "perf") return;
        clearTimeout(timer);
        child.off("message", onMessage);
        resolve(message);
      };
      child.on("message", onMessage);
      child.send({ type: "perf" });
    });
  }

  const request = async (method, requestPath, body) => {
    const response = await fetch(`${baseUrl}${requestPath}`, {
      method,
      headers: {
        authorization: `Bearer ${token}`,
        ...(body ? { "content-type": "application/json" } : {}),
      },
      ...(body ? { body: JSON.stringify(body) } : {}),
    });
    const text = await response.text();
    if (!response.ok) {
      throw new Error(`${method} ${requestPath} → ${response.status}: ${text.slice(0, 200)}`);
    }
    return text ? JSON.parse(text) : null;
  };

  return { child, ready, exited, probe, request, stderrTail: () => stderrTail };
}

/** 每 1s 一次（前 10s）之后每 5s 一次，直到总时长。 */
async function sampleIdle(probe, seconds) {
  const samples = [];
  const startedAt = performance.now();
  let nextAt = 0;
  while (true) {
    const elapsed = performance.now() - startedAt;
    if (elapsed >= seconds * 1000) break;
    if (elapsed >= nextAt) {
      const snapshot = await probe();
      samples.push({ at: Math.round(elapsed), ...snapshot });
      nextAt = elapsed < 10_000 ? elapsed + 1_000 : elapsed + 5_000;
    }
    await sleep(100);
  }
  return samples;
}

async function pickLargestSessions(dir, count) {
  const names = (await readdir(dir)).filter((name) => name.endsWith(".jsonl"));
  const sized = await Promise.all(
    names.map(async (name) => ({ name, size: (await stat(path.join(dir, name))).size })),
  );
  return sized.sort((a, b) => b.size - a.size).slice(0, count);
}

function summarize(samples) {
  const at = (target) => samples.reduce((best, row) => (Math.abs(row.at - target) < Math.abs(best.at - target) ? row : best));
  if (!samples.length) return null;
  return {
    atReadyMB: samples[0].rssMB,
    after5sMB: at(5_000).rssMB,
    finalMB: samples.at(-1).rssMB,
    heapUsedFinalMB: samples.at(-1).heapUsedMB,
    peakMB: Math.max(...samples.map((row) => row.rssMB)),
    idleCpuAvg: Math.round((samples.filter((row) => row.at >= 10_000).reduce((sum, row) => sum + row.cpu, 0) /
      Math.max(1, samples.filter((row) => row.at >= 10_000).length)) * 10) / 10,
  };
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  // 与桌面端一致：父子进程必须是同一份运行时，否则 V8 序列化版本不同，IPC 握手直接失败。
  // --electron 时先把自己在 Electron 自带的 Node 里重新拉起一次（同 release-smoke.mjs）。
  if (options.electron && !process.versions.electron) {
    const relaunched = spawnSync(
      resolveExecPath(options).execPath,
      [fileURLToPath(import.meta.url), ...process.argv.slice(2)],
      {
        env: { ...process.env, ELECTRON_RUN_AS_NODE: "1", NODE_OPTIONS: "", NODE_PATH: "" },
        stdio: "inherit",
      },
    );
    if (relaunched.error) throw relaunched.error;
    process.exit(relaunched.status ?? 1);
  }
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-baseline-"));
  const dirs = {
    home: path.join(root, "home"),
    sessionsDir: path.join(root, "sessions"),
    workspace: path.join(root, "workspace"),
    worktreesDir: path.join(root, "worktrees"),
  };
  await Promise.all(Object.values(dirs).map((dir) => mkdir(dir, { recursive: true })));
  const token = randomBytes(24).toString("hex");
  const result = { runtime: resolveExecPath(options).label, timeToReadyMs: null, idle: null, warm: [] };

  const server = startServer(options, buildEnv(dirs, token, options.electron), token);
  try {
    const ready = await server.ready;
    result.timeToReadyMs = Math.round(ready.ms);
    result.version = ready.version;
    log(options, `ready in ${result.timeToReadyMs}ms (${ready.url}, v${ready.version})`);

    const idleSamples = await sampleIdle(server.probe, options.seconds);
    result.idle = summarize(idleSamples);
    result.idleSamples = idleSamples;
    log(options, `idle over ${options.seconds}s:`, result.idle);

    if (options.sessionsFrom) {
      const picked = await pickLargestSessions(options.sessionsFrom, options.warm);
      for (const entry of picked) {
        await copyFile(path.join(options.sessionsFrom, entry.name), path.join(dirs.sessionsDir, entry.name));
      }
      const request = server.request;
      const listedAt = performance.now();
      const { sessions } = await request("GET", "/sessions");
      const listMs = Math.round(performance.now() - listedAt);
      log(options, `GET /sessions → ${sessions.length} sessions in ${listMs}ms`);
      result.listSessionsMs = listMs;
      await sleep(1500);
      const afterList = await server.probe();
      result.afterList = { rssMB: afterList.rssMB, heapUsedMB: afterList.heapUsedMB };
      log(options, "after list:", result.afterList);

      for (const entry of picked) {
        const filePath = path.join(dirs.sessionsDir, entry.name);
        const switchedAt = performance.now();
        const switched = await request("POST", "/session/switch", { filePath });
        const switchMs = Math.round(performance.now() - switchedAt);
        // 切换后持续采样到 settle 秒：区分「还没回收的垃圾」与「真的被留住的对象」
        const series = [];
        for (const at of [1_500, 5_000, 10_000, 20_000]) {
          if (at > options.settle * 1000) break;
          await sleep(at - (series.at(-1)?.at ?? 0));
          const snapshot = await server.probe();
          series.push({ at, rssMB: snapshot.rssMB, heapUsedMB: snapshot.heapUsedMB });
        }
        const row = {
          file: entry.name.slice(0, 40),
          sizeMB: Math.round((entry.size / 1048576) * 10) / 10,
          messages: switched.messages?.length ?? null,
          switchMs,
          series,
        };
        result.warm.push(row);
        log(options, "switch:", row);
      }
    }
  } catch (error) {
    result.error = error instanceof Error ? error.message : String(error);
    log(options, `failed: ${result.error}`);
    process.exitCode = 1;
  } finally {
    if (server.child.connected) {
      try {
        server.child.send({ type: "shutdown" });
      } catch {
        server.child.kill();
      }
    }
    const exit = await Promise.race([server.exited, sleep(5_000).then(() => null)]);
    if (!exit) server.child.kill();
    else log(options, `server exited (${exit.code ?? exit.signal})`);
    await rm(root, { recursive: true, force: true });
  }
  if (result.error) {
    for (const line of server.stderrTail()) console.error(`[agent-server] ${line}`);
  }
  if (options.json) console.log(JSON.stringify(result, null, 2));
}

await main();
