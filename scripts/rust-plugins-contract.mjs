#!/usr/bin/env node
/**
 * 宿主侧插件 / hooks 路由的契约 fixtures（`meowcode-rs/fixtures/plugins/`）。
 *
 *   node scripts/rust-plugins-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-plugins-contract.mjs record   用 Node 服务端逐个跑用例，把响应录到
 *                                                   `node/<name>.json`
 *   node scripts/rust-plugins-contract.mjs record <name-filter>   只录匹配的几条
 *   node scripts/rust-plugins-contract.mjs check    重跑并与录制比对（改了 Node 语义时用）
 *
 * 目前接管的路由只有 `GET /hooks/config`：三层 Claude Code settings 的读取与设置页摘要。
 * 另录一组**模块级**用例：插件数据文件（`src/plugins/storage.ts` 的 `createPluginStorage`）。
 * 侧车路由表只做精确路径匹配，`/plugins/<id>/storage` 暂时转发不过去；这一组守的是
 * `meow-plugin::install` 的落盘字节（文件名净化、两空格 JSON、无结尾换行、键序），
 * 等路由表支持参数化路径后可以直接接线。
 * 路由逐条读**磁盘**与环境变量（`MEOWCODE_CC_HOOKS_HOME` / `_SCOPE` / `_RUN_MODE` /
 * `MEOWCODE_PLUGINS`），不碰 Node 的插件系统内存态，因此可以整体搬到 Rust 旁路。
 *
 * `GET /plugins`、`POST /plugins/{disabled,reload,mcp-credentials,mcp/authorize,mcp/revoke}`、
 * `GET /marketplace/mine` 读或改 `pluginSystem` / `McpManager` 的内存态，Rust 是独立进程，
 * 没有等价状态——这些不录，也不接管（见 `routes_plugins.rs` 模块文档）。
 *
 * 归一化只有两个占位符：`<home>`（`MEOWCODE_CC_HOOKS_HOME`）与 `<workspace>`。替换后再把
 * 反斜杠转成正斜杠，Windows 录、Linux 跑都能比；其余字节（键序、缺省值、排序、V8 文案）原样比较。
 *
 * **零真实网络 / 每例一个全新进程**：`/hooks/config` 不走 provider，但插件系统启动会展开
 * 内置插件；用例之间环境变量不同（scope / runMode / disabled），复用进程会串味。
 */
import { execFileSync, fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "plugins");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "plugins-contract-token";
const storageDir = path.join(fixturesDir, "storage");
const HOME_PLACEHOLDER = "<home>";
const WORKSPACE_PLACEHOLDER = "<workspace>";

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const settings = (hooks) => JSON.stringify({ hooks });
const raw = (text) => text;

const command = (shell, extra = {}) => ({ type: "command", command: shell, ...extra });
const group = (hooks, matcher) => (matcher === undefined ? { hooks } : { matcher, hooks });

function buildCases() {
  const cases = [];
  const add = (testCase) => cases.push({ method: "GET", path: "/hooks/config", ...testCase });

  add({ name: "hooks-config.no-files" });

  add({
    name: "hooks-config.user-basic",
    home: {
      ".claude/settings.json": settings({
        PreToolUse: [group([command("echo hi")], "Bash")],
      }),
    },
  });

  add({
    name: "hooks-config.timeouts-and-matchers",
    home: {
      ".claude/settings.json": settings({
        Stop: [
          group([command("a", { timeout: 0 }), command("b"), command("c", { timeout: 12.5 })]),
          group([command("d", { timeout: "30" })], ""),
        ],
      }),
    },
  });

  add({
    name: "hooks-config.layers-default-scope",
    home: {
      ".claude/settings.json": settings({
        SessionEnd: [group([command("user-end")])],
      }),
    },
    workspace: {
      ".claude/settings.json": settings({
        PreToolUse: [group([command("project-pre")], "Edit")],
      }),
      ".claude/settings.local.json": settings({
        Stop: [group([command("local-stop")])],
      }),
    },
  });

  add({
    name: "hooks-config.workspace-included",
    env: { hooksScope: JSON.stringify({ user: true, workspace: true }) },
    home: {
      ".claude/settings.json": settings({
        SessionEnd: [group([command("user-end")])],
      }),
    },
    workspace: {
      ".claude/settings.json": settings({
        PreToolUse: [group([command("project-pre")], "Edit")],
      }),
      ".claude/settings.local.json": settings({
        Stop: [group([command("local-stop")])],
      }),
    },
  });

  add({
    name: "hooks-config.user-excluded",
    env: { hooksScope: JSON.stringify({ user: false, workspace: true }) },
    home: {
      ".claude/settings.json": settings({
        PreToolUse: [group([command("user-pre")], "Bash")],
      }),
    },
    workspace: {
      ".claude/settings.local.json": settings({
        PostToolUse: [group([command("local-post")])],
      }),
    },
  });

  add({
    name: "hooks-config.scope-malformed",
    env: { hooksScope: "{not json" },
    home: {
      ".claude/settings.json": settings({
        PreToolUse: [group([command("user-pre")], "Bash")],
      }),
    },
  });

  add({
    name: "hooks-config.run-mode-ask",
    env: { hooksRunMode: "ask" },
  });

  add({
    name: "hooks-config.unsupported-events",
    home: {
      ".claude/settings.json": settings({
        Notification: [group([command("n1"), command("n2")]), group([command("n3")])],
        PreToolUse: [group([command("p1")])],
      }),
      ".claude/settings.local.json": settings({
        Notification: [group([command("n4")])],
        UnknownEvent: [],
      }),
    },
  });

  add({
    name: "hooks-config.empty-settings",
    home: { ".claude/settings.json": "{}" },
    workspace: { ".claude/settings.json": '{"hooks":{}}' },
  });

  add({
    name: "hooks-config.hooks-empty-array",
    home: { ".claude/settings.json": '{"hooks":[]}' },
  });

  add({
    name: "hooks-config.hooks-not-array",
    home: {
      ".claude/settings.json": '{"hooks":{"PreToolUse":{"matcher":"Bash"},"Stop":"nope"}}',
    },
  });

  add({
    name: "hooks-config.non-object-settings",
    home: { ".claude/settings.json": "[]" },
    workspace: { ".claude/settings.local.json": '"text"' },
  });

  add({
    name: "hooks-config.non-command-hooks",
    home: {
      ".claude/settings.json": settings({
        PreToolUse: [
          group([
            { type: "prompt", prompt: "x" },
            { type: "command" },
            { type: "command", command: "" },
            { type: "command", command: 0 },
            command("kept"),
          ]),
        ],
        Stop: [group([{ prompt: "no type" }, command("stop-kept", { timeout: 5 })])],
      }),
    },
  });

  add({
    name: "hooks-config.event-sort",
    home: {
      ".claude/settings.json": settings({
        Stop: [group([command("user-stop")])],
        PostCompact: [group([command("user-compact")])],
      }),
    },
    workspace: {
      ".claude/settings.json": settings({
        PreToolUse: [group([command("project-pre")])],
        SessionStart: [group([command("project-start")])],
      }),
    },
  });

  add({
    name: "hooks-config.duplicate-event-keys",
    home: {
      ".claude/settings.json": raw(
        '{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"first"}]}],' +
          '"PreToolUse":[{"hooks":[{"type":"command","command":"pre"}]}],' +
          '"Stop":[{"hooks":[{"type":"command","command":"last"}]}]}}',
      ),
    },
  });

  add({
    name: "hooks-config.plugin-disabled",
    env: { pluginsDisabled: ["claude-code-hooks"] },
  });

  add({
    name: "hooks-config.plugin-disabled-other",
    env: { pluginsDisabled: ["computer-control"] },
  });

  add({
    name: "hooks-config.malformed-json",
    home: { ".claude/settings.json": "{not json" },
  });

  add({
    name: "hooks-config.truncated-json",
    workspace: { ".claude/settings.json": '{"hooks":' },
  });

  add({
    name: "hooks-config.trailing-comma",
    home: { ".claude/settings.json": "[1,]" },
  });

  add({
    name: "hooks-config.trailing-garbage",
    home: { ".claude/settings.json": '{"a":1}x' },
  });

  add({
    name: "hooks-config.empty-file",
    home: { ".claude/settings.json": "" },
  });

  return cases;
}

// ---------------------------------------------------------------------------
// 插件数据（模块级）
// ---------------------------------------------------------------------------

function storageCases() {
  return [
    { name: "storage.empty-get", pluginId: "demo", ops: [{ op: "get", key: "missing" }] },
    {
      name: "storage.set-get",
      pluginId: "demo",
      ops: [
        { op: "set", key: "theme", value: "dark" },
        { op: "get", key: "theme" },
      ],
    },
    {
      name: "storage.set-nested",
      pluginId: "demo",
      ops: [
        { op: "set", key: "config", value: { a: 1, b: [true, null, "x"], c: { d: 2 } } },
        { op: "get", key: "config" },
      ],
    },
    {
      name: "storage.delete-existing-and-missing",
      pluginId: "demo",
      tree: { ".meowcode/plugin-data/demo.json": '{\n  "keep": 1,\n  "drop": 2\n}' },
      ops: [
        { op: "delete", key: "drop" },
        { op: "delete", key: "absent" },
        { op: "get", key: "keep" },
      ],
    },
    {
      name: "storage.integer-key-order",
      pluginId: "demo",
      tree: { ".meowcode/plugin-data/demo.json": '{"z":1,"10":"a","2":"b"}' },
      ops: [
        { op: "set", key: "y", value: 2 },
        { op: "set", key: "1", value: "one" },
      ],
    },
    {
      name: "storage.sanitize-id",
      pluginId: "a/b c",
      ops: [{ op: "set", key: "k", value: "v" }],
    },
    {
      name: "storage.corrupt-file",
      pluginId: "demo",
      tree: { ".meowcode/plugin-data/demo.json": "{bad" },
      ops: [
        { op: "get", key: "x" },
        { op: "set", key: "x", value: 1 },
      ],
    },
    {
      name: "storage.unicode-keys",
      pluginId: "demo",
      ops: [
        { op: "set", key: "键", value: "值" },
        { op: "set", key: "emoji", value: "😀" },
        { op: "get", key: "键" },
      ],
    },
    {
      name: "storage.overwrite-key",
      pluginId: "demo",
      ops: [
        { op: "set", key: "a", value: 1 },
        { op: "set", key: "b", value: 2 },
        { op: "set", key: "a", value: 3 },
      ],
    },
    {
      name: "storage.null-value",
      pluginId: "demo",
      ops: [
        { op: "set", key: "nil", value: null },
        { op: "get", key: "nil" },
      ],
    },
  ];
}

async function readStorageTree(root) {
  const base = path.join(root, ".meowcode", "plugin-data");
  const out = {};
  let names;
  try {
    names = await readdir(base);
  } catch {
    return out;
  }
  for (const name of names.sort()) {
    out[`.meowcode/plugin-data/${name}`] = await readFile(path.join(base, name), "utf8");
  }
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

async function recordStorageCase(testCase) {
  const { createPluginStorage } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "plugins", "storage.js")).href
  );
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-plugins-storage-"));
  try {
    await materializeTree(root, testCase.tree);
    const storage = createPluginStorage(testCase.pluginId, root);
    const results = [];
    for (const op of testCase.ops) {
      if (op.op === "get") {
        const value = await storage.get(op.key);
        results.push(
          value === undefined ? { op: "get", found: false } : { op: "get", found: true, value },
        );
      } else if (op.op === "set") {
        await storage.set(op.key, op.value);
        results.push({ op: "set" });
      } else {
        await storage.delete(op.key);
        results.push({ op: "delete" });
      }
    }
    return { results, tree: await readStorageTree(root) };
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function writeStorageCases() {
  await mkdir(storageDir, { recursive: true });
  await writeFile(
    path.join(storageDir, "cases.json"),
    `${JSON.stringify({ cases: storageCases() }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `wrote ${storageCases().length} plugin data cases to meowcode-rs/fixtures/plugins/storage/cases.json`,
  );
}

async function recordStorage(filter) {
  const cases = storageCases().filter((testCase) => !filter || testCase.name.includes(filter));
  await mkdir(path.join(storageDir, "node"), { recursive: true });
  for (const testCase of cases) {
    const recording = await recordStorageCase(testCase);
    await writeFile(
      path.join(storageDir, "node", `${testCase.name}.json`),
      `${JSON.stringify(recording, null, 2)}\n`,
      "utf8",
    );
    console.log(`recorded ${testCase.name}`);
  }
  console.log(`${cases.length} plugin data cases recorded`);
}

async function checkStorage() {
  let failures = 0;
  for (const testCase of storageCases()) {
    const file = path.join(storageDir, "node", `${testCase.name}.json`);
    const expected = JSON.parse(await readFile(file, "utf8"));
    const actual = await recordStorageCase(testCase);
    if (JSON.stringify(expected) !== JSON.stringify(actual)) {
      failures += 1;
      console.error(`DRIFT ${testCase.name}`);
    }
  }
  if (failures) {
    console.error(`${failures} plugin data cases drifted from the recording`);
    process.exitCode = 1;
    return;
  }
  console.log("all plugin data cases match the recording");
}

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

async function writeCases() {
  const cases = buildCases();
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(
      {
        homePlaceholder: HOME_PLACEHOLDER,
        workspacePlaceholder: WORKSPACE_PLACEHOLDER,
        cases: cases.map((testCase) => ({
          name: testCase.name,
          method: testCase.method,
          path: testCase.path,
          ...(testCase.env ? { env: testCase.env } : {}),
          home: testCase.home ?? {},
          workspace: testCase.workspace ?? {},
        })),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  await writeStorageCases();
  console.log(`wrote ${cases.length} plugin host cases to meowcode-rs/fixtures/plugins/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

function buildEnv(root, testCase) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  const home = path.join(root, "home");
  const workspace = path.join(root, "workspace");
  return {
    ...env,
    USERPROFILE: home,
    HOME: home,
    MEOWCODE_HOME_DIR: home,
    MEOWCODE_SERVER_PORT: "0",
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: workspace,
    MEOWCODE_CC_HOOKS_HOME: home,
    MEOWCODE_CC_HOOKS_SCOPE:
      testCase.env?.hooksScope ?? JSON.stringify({ user: true, workspace: false }),
    MEOWCODE_HOOKS_RUN_MODE: testCase.env?.hooksRunMode ?? "auto",
    MEOWCODE_PLUGINS: JSON.stringify({
      disabled: testCase.env?.pluginsDisabled ?? ["computer-control"],
    }),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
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
      () => reject(new Error(`Agent server not ready in 60s\n${stderr}`)),
      60_000,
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
  return { child, ready, exited, stderr: () => stderr };
}

async function shutdown(server) {
  server.child.send({ type: "shutdown" }, () => undefined);
  await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
  if (server.child.exitCode === null && server.child.signalCode === null) {
    try {
      execFileSync("taskkill", ["/T", "/F", "/PID", String(server.child.pid)], { stdio: "ignore" });
    } catch {
      /* 已经退出了 */
    }
  }
}

async function materializeTree(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

/** 根目录 → 占位符，反斜杠 → `/`：只在字符串确实以根开头时转换。 */
function normalizePathText(text, root, placeholder) {
  const normalizedRoot = root.replace(/\\/g, "/");
  const normalized = text.replace(/\\/g, "/");
  const escaped = JSON.stringify(root).slice(1, -1).replace(/\\\\/g, "\\\\");
  for (const [candidate, marker] of [
    [root, placeholder],
    [normalizedRoot, placeholder],
    [escaped, placeholder],
  ]) {
    if (candidate && text.startsWith(candidate)) {
      return marker + text.slice(candidate.length).replace(/\\/g, "/");
    }
    if (candidate && normalized.startsWith(candidate)) {
      return marker + normalized.slice(candidate.length);
    }
  }
  return text;
}

function normalizeBody(value, root, placeholder) {
  if (typeof value === "string") return normalizePathText(value, root, placeholder);
  if (Array.isArray(value)) return value.map((item) => normalizeBody(item, root, placeholder));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, normalizeBody(item, root, placeholder)]),
    );
  }
  return value;
}

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-plugins-contract-"));
  const env = buildEnv(root, testCase);
  await materializeTree(path.join(root, "home"), testCase.home);
  await materializeTree(path.join(root, "workspace"), testCase.workspace);
  const server = startNodeServer(env);
  try {
    const url = await server.ready;
    const response = await fetch(`${url}${testCase.path}`, {
      headers: { authorization: `Bearer ${TOKEN}` },
    });
    const text = await response.text();
    const body = normalizeBody(
      JSON.parse(text),
      path.join(root, "home"),
      HOME_PLACEHOLDER,
    );
    const normalized = normalizeBody(body, path.join(root, "workspace"), WORKSPACE_PLACEHOLDER);
    return {
      status: response.status,
      contentType: response.headers.get("content-type"),
      body: normalized,
    };
  } finally {
    await shutdown(server);
    await rm(root, { recursive: true, force: true });
  }
}

async function record(filter) {
  const cases = buildCases().filter((testCase) => !filter || testCase.name.includes(filter));
  await mkdir(path.join(fixturesDir, "node"), { recursive: true });
  for (const testCase of cases) {
    const recording = await recordCase(testCase);
    await writeFile(
      path.join(fixturesDir, "node", `${testCase.name}.json`),
      `${JSON.stringify(recording, null, 2)}\n`,
      "utf8",
    );
    console.log(`recorded ${testCase.name}`);
  }
  console.log(`${cases.length} plugin host cases recorded`);
  await recordStorage(filter);
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

async function check() {
  let failures = 0;
  for (const testCase of buildCases()) {
    const file = path.join(fixturesDir, "node", `${testCase.name}.json`);
    const expected = JSON.parse(await readFile(file, "utf8"));
    const actual = await recordCase(testCase);
    if (JSON.stringify(expected) !== JSON.stringify(actual)) {
      failures += 1;
      console.error(`DRIFT ${testCase.name}`);
      console.error(`  node: ${JSON.stringify(actual)}`);
      console.error(`  file: ${JSON.stringify(expected)}`);
    }
  }
  if (failures) {
    console.error(`${failures} cases drifted from the recording`);
    process.exitCode = 1;
    return;
  }
  console.log("all plugin host cases match the recording");
  await checkStorage();
}

const [, , commandName, filter] = process.argv;
if (commandName === "write") await writeCases();
else if (commandName === "record") await record(filter);
else if (commandName === "check") await check();
else {
  console.error("usage: node scripts/rust-plugins-contract.mjs write|record|check [name-filter]");
  process.exitCode = 1;
}
