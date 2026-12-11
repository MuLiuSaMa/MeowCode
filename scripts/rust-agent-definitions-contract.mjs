#!/usr/bin/env node
/**
 * `GET /agent-definitions` 的路由级契约（`meowcode-rs/fixtures/agent-definitions/cases.json`）。
 *
 *   node scripts/rust-agent-definitions-contract.mjs record   起 Node 服务端逐个跑用例，把状态码、
 *                                                             `content-type` / `cache-control` 原文
 *                                                             与响应体（`JSON.stringify` 原文）写进
 *                                                             `cases.json`
 *   node scripts/rust-agent-definitions-contract.mjs check    重新跑一遍并与 `cases.json` 逐字节比对
 *
 * 先 `pnpm build:agent`（`dist/` 是 `tsc` 产物）。
 *
 * 与技能路由契约（`scripts/rust-skills-contract.mjs`）的区别：这条路由没有 runtime 状态，
 * 载荷全部来自 `meow-agents` 的静态注册表与 `meow-tools` 的工具定义名，所以用例表很薄——
 * 只钉「路由命中 / 方法或路径不匹配时的 404 / 缺令牌的 401」与 200 响应的逐字节载荷。
 * 键序是契约：Rust 侧比的是 `bodyText` 这个字符串本身，不是解析后的 JSON 值。
 *
 * 每条用例都用一个全新的 Node 进程：路由本身无状态，但这样 401 / 404 用例不会被前一条的
 * 连接或缓存影响，录出来的就是冷启动时客户端看到的东西。
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "agent-definitions");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "agent-definitions-contract-token";

/** 用例表：请求部分固定，期望值由 `record` 从 Node 真服务器录。 */
const cases = [
  // 正常命中：载荷 = 角色注册表 + 档位注册表 + 工具定义名，三者都是静态的
  { name: "agent-definitions.get", method: "GET", path: "/agent-definitions" },
  // 路由只按 pathname 匹配：查询串不参与，响应与上一条逐字节相同
  {
    name: "agent-definitions.get-with-query",
    method: "GET",
    path: "/agent-definitions?workspace=D%3A%2Fwork&refresh=1",
  },
  // Node 的路由是精确匹配：方法不对、路径多一个斜杠都落到最外层 404
  { name: "agent-definitions.post-is-404", method: "POST", path: "/agent-definitions" },
  {
    name: "agent-definitions.trailing-slash-is-404",
    method: "GET",
    path: "/agent-definitions/",
  },
  // 鉴权在路由分支之前：不带令牌连 404 都拿不到
  {
    name: "agent-definitions.missing-token-is-401",
    method: "GET",
    path: "/agent-definitions",
    anonymous: true,
  },
];

function buildEnv(root, token) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    MEOWCODE_HOME_DIR: root,
    USERPROFILE: root,
    HOME: root,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: token,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_MARKETPLACE_DIR: path.join(root, "marketplace"),
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
  };
}

function startNodeServer(env) {
  const child = fork(serverScript, [], {
    cwd: repoRoot,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
  });
  let stderr = "";
  child.stdout.resume();
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4_000);
  });
  const exited = new Promise((resolve) => child.once("exit", resolve));
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`Agent server not ready in 20s\n${stderr}`)),
      20_000,
    );
    child.on("message", (message) => {
      if (message?.type !== "ready" || !message.url) return;
      clearTimeout(timer);
      resolve(message.url);
    });
    void exited.then((code) => {
      clearTimeout(timer);
      reject(new Error(`Agent server exited before ready (${code})\n${stderr}`));
    });
  });
  return { child, ready, exited };
}

/** 跑一条用例：返回要写进 `cases.json` 的期望值。 */
async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-agent-definitions-"));
  try {
    await mkdir(path.join(root, "sessions"), { recursive: true });
    const server = startNodeServer(buildEnv(root, TOKEN));
    try {
      const baseUrl = await server.ready;
      const headers = testCase.anonymous ? {} : { authorization: `Bearer ${TOKEN}` };
      const response = await fetch(`${baseUrl}${testCase.path}`, {
        method: testCase.method,
        headers,
      });
      const bodyText = await response.text();
      // 载荷里不该出现临时目录：出现了说明某段数据被录制机污染
      if (bodyText.includes(root) || bodyText.includes(root.replace(/\\/g, "\\\\"))) {
        throw new Error(`${testCase.name}: the response leaks the temporary root`);
      }
      return {
        status: response.status,
        contentType: response.headers.get("content-type"),
        cacheControl: response.headers.get("cache-control"),
        // 键序是契约：Rust 侧比的是这个字符串本身，不是解析后的 JSON 值
        bodyText,
      };
    } finally {
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function record() {
  const recorded = [];
  for (const testCase of cases) {
    recorded.push({ ...testCase, expect: await recordCase(testCase) });
    console.log(`recorded ${testCase.name}`);
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify({ token: TOKEN, cases: recorded }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} /agent-definitions cases to ${path
      .relative(repoRoot, casesPath)
      .split(path.sep)
      .join("/")}`,
  );
}

/** 首个差异的字节位置与前后文；没有差异返回 `""`。 */
function describeFirstDifference(expected, actual) {
  const expectedBytes = Buffer.from(expected, "utf8");
  const actualBytes = Buffer.from(actual, "utf8");
  const shared = Math.min(expectedBytes.length, actualBytes.length);
  let offset = 0;
  while (offset < shared && expectedBytes[offset] === actualBytes[offset]) offset += 1;
  if (offset === expectedBytes.length && offset === actualBytes.length) return "";
  const slice = (bytes) => {
    const start = Math.max(0, offset - 60);
    const end = Math.min(bytes.length, offset + 60);
    return bytes.subarray(start, end).toString("utf8");
  };
  return `first difference at byte ${offset} (expected ${expectedBytes.length} bytes, got ${actualBytes.length})\n  expected …${slice(expectedBytes)}…\n  actual   …${slice(actualBytes)}…`;
}

async function check() {
  const expected = JSON.parse(await readFile(casesPath, "utf8"));
  if (expected.token !== TOKEN) throw new Error(`${casesPath} was recorded with another token`);
  let failures = 0;
  for (const testCase of expected.cases) {
    const actual = await recordCase(testCase);
    if (JSON.stringify(actual) === JSON.stringify(testCase.expect)) {
      console.log(`ok ${testCase.name}`);
      continue;
    }
    failures += 1;
    if (actual.status !== testCase.expect.status) {
      console.error(`${testCase.name}: status ${actual.status} != ${testCase.expect.status}`);
    }
    for (const key of ["contentType", "cacheControl"]) {
      if (actual[key] !== testCase.expect[key]) {
        console.error(`${testCase.name}: ${key} ${actual[key]} != ${testCase.expect[key]}`);
      }
    }
    if (actual.bodyText !== testCase.expect.bodyText) {
      console.error(`${testCase.name}: body drifted\n${describeFirstDifference(testCase.expect.bodyText, actual.bodyText)}`);
    }
  }
  if (failures > 0) {
    throw new Error(`${failures} of ${expected.cases.length} /agent-definitions cases drifted; re-run \`record\``);
  }
  console.log(`all ${expected.cases.length} /agent-definitions cases match the recording byte for byte`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error(
    "usage: node scripts/rust-agent-definitions-contract.mjs <record|check>",
  );
  process.exitCode = 1;
}
