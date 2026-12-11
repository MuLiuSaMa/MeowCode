#!/usr/bin/env node
/**
 * 导入补齐的契约 fixtures（`meowcode-rs/fixtures/import-extra/`）。
 *
 *   node scripts/rust-import-extra-contract.mjs write    写用例表 `cases.json`
 *   node scripts/rust-import-extra-contract.mjs record   直接调 Node 的**真实函数**
 *                                                        （`dist/server/data-import.js` 的
 *                                                        `planImport` / `applyImportItem`），
 *                                                        把 plan / apply 结果与落盘树录到 `node/`
 *
 * 与 `scripts/rust-import-contract.mjs` / `rust-import-write-contract.mjs` 的分工：那两份走
 * HTTP 路由、守的是路由层；这一份只补 data-import.ts 里**逐函数查重发现的缺口**，绕开路由
 * 直接量函数，所以能钉住「plan 的每一条 item 字节 + 会话正文」。
 *
 * 已补的两个缺口：
 *  1. WorkBuddy 正文的 `clipMessage`：Node 在 `workBuddyLineToMessage` 里就把超过 2 万个
 *     UTF-16 码元的正文截断（`…（已截断）`），Rust 的 `workbuddy_line_to_user_text` 漏了。
 *     用例同时钉 20000（不截）、20001（截）、以及代理对切在第 20000 个码元中间。
 *  2. OpenCode 的 `environment` 只判 `typeof === "object"`（**数组也算**），所以
 *     `environment: ["A=1"]` 会原样进 plan 与 `mcp.json`；Rust 的 `McpServerEntry.env`
 *     只收对象时会把数组丢掉。
 *
 * 每条用例都用一个全新的临时目录：plan / apply 都会读盘，复用会让顺序影响结果。
 * `<root>` 是临时目录占位符；会话文件里的随机 id 与时间戳按首次出现编号成占位符
 * （口径与 `rust-import-write-contract.mjs` 相同，两边各跑一遍同一套归一化再比字节）。
 *
 * 不收录的边界：`clipMessage` 正好切在代理对中间时，JS 会留下孤立代理、`JSON.stringify`
 * 写成 `\ud83d` 转义；Rust 的 `String` 表示不了孤立代理（`meow_store::js::slice` 统一补
 * U+FFFD），这一处无法逐字节对齐，fixture 只钉整段截断（20000 / 20001）。
 */
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "import-extra");
const ROOT_PLACEHOLDER = "<root>";
const dataImport = await import(pathToFileURL(path.join(repoRoot, "dist", "server", "data-import.js")).href);

const jsonl = (rows) => `${rows.map((row) => JSON.stringify(row)).join("\n")}\n`;

// ---- 用例素材 ----

/** 20001 个 UTF-16 码元：越过 `MAX_MESSAGE_CHARS` 一个码元。 */
const OVER = "x".repeat(20_001);
/** 正好 20000 个码元：不截断。 */
const EXACT = "y".repeat(20_000);

/**
 * 首行是包裹在 `<system-reminder>` 里的真实提问（peek 也靠它取标题）：
 * 标题因此是 40 个 `x`，时间戳固定，会话文件名可复现。
 */
const workBuddyLongJsonl = jsonl([
  {
    id: "m0",
    timestamp: 1792245106000,
    type: "message",
    role: "user",
    content: [
      {
        type: "input_text",
        text: `<system-reminder data-role="user-context">\nOS Version: win32\n</system-reminder>\n<user_query>${OVER}</user_query>`,
      },
    ],
  },
  {
    id: "m1",
    timestamp: 1792245106001,
    type: "message",
    role: "assistant",
    content: [{ type: "output_text", text: EXACT }],
  },
  {
    id: "m2",
    timestamp: 1792245106002,
    type: "message",
    role: "assistant",
    content: [{ type: "output_text", text: OVER }],
  },
]);

/**
 * 手写而不是 `JSON.stringify`：让 `obj.environment` 的文档顺序是 `b` → `2` → `N`，
 * 这样才量得到 JS 把数组索引键 `"2"` 提到最前的键序（`JSON.stringify` 会先排好）。
 */
const opencodeEnvArrayConfig = `{
  "mcp": {
    "servers": {
      "arr": { "type": "local", "command": ["npx", "x"], "environment": ["A=1", "B=2"] },
      "obj": { "type": "local", "command": ["npx", "y"], "environment": { "b": "3", "2": "two", "N": 2 } },
      "remote": { "type": "remote", "url": "https://x.example/mcp", "environment": ["Z"] }
    }
  }
}
`;

// ---- 用例表 ----

const cases = [
  {
    name: "apply-one.tasks.workbuddy-long-messages",
    appId: "workbuddy",
    groups: ["tasks"],
    apply: { group: "tasks", index: 0 },
    tree: {
      ".workbuddy/projects/p-1/01a10f33-b629-7053-8743-14fe151203fa.jsonl": workBuddyLongJsonl,
    },
  },
  {
    name: "plan.opencode.mcp-environment-array",
    appId: "opencode",
    groups: ["mcp"],
    apply: { group: "mcp", index: 0 },
    tree: {
      ".config/opencode/opencode.json": opencodeEnvArrayConfig,
    },
  },
];

// ---- 归一化（与 Rust 测试里的实现同规格） ----

function sanitizeCwd(cwd) {
  return cwd
    .replace(/^([a-zA-Z]):\\?/, "$1-")
    .replace(/[<>:"/\\|?*\s]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

function normalizeTreeText(text, root, idMap, isSessionFile) {
  let out = text;
  out = out.split(sanitizeCwd(root)).join(ROOT_PLACEHOLDER);
  out = out.split(root.replace(/\\/g, "\\\\")).join(ROOT_PLACEHOLDER);
  out = out.split(root).join(ROOT_PLACEHOLDER);
  if (isSessionFile) {
    out = out.replace(/"(id|parentId)":"((?:[^"\\]|\\.)*)"/g, (_match, key, value) => {
      if (!idMap.has(value)) idMap.set(value, `<id-${idMap.size}>`);
      return `"${key}":"${idMap.get(value)}"`;
    });
  }
  out = out.replace(/"timestamp":"(?:[^"\\]|\\.)*"/g, '"timestamp":"<timestamp>"');
  return out;
}

/** plan / apply 结果里万一带出绝对路径，统一换成占位符。 */
function normalizeValue(value, root) {
  if (typeof value === "string") {
    return value.split(root.replace(/\\/g, "\\\\")).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
  }
  if (Array.isArray(value)) return value.map((item) => normalizeValue(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, normalizeValue(item, root)]),
    );
  }
  return value;
}

/**
 * `plan` 的每一项按 `ImportPlanItem` 的声明顺序取出（`session` 是闭包，不参与）。
 * 录成字符串而不是对象：比的是 Node 的 `JSON.stringify` 与 Rust 的 `node_json` 的**字节**。
 */
function planItemText(item, root) {
  const shaped = {
    group: item.group,
    name: item.name,
    ...(item.key !== undefined ? { key: item.key } : {}),
    ...(item.sourcePath !== undefined ? { sourcePath: item.sourcePath } : {}),
    ...(item.targetName !== undefined ? { targetName: item.targetName } : {}),
    ...(item.indexLine !== undefined ? { indexLine: item.indexLine } : {}),
    ...(item.entry !== undefined ? { entry: item.entry } : {}),
  };
  return JSON.stringify(normalizeValue(shaped, root));
}

/** 只看 `<root>/.meowcode/**` 与 `<root>/sessions/*.jsonl`（`index.json` 由写契约守）。 */
async function readTree(root) {
  const raw = {};
  const walk = async (dir, prefix) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const relative = `${prefix}/${entry.name}`;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        await walk(full, relative);
        continue;
      }
      raw[relative] = await readFile(full, "utf8").catch(() => "");
    }
  };
  await walk(path.join(root, ".meowcode"), ".meowcode");
  let names = [];
  try {
    names = await readdir(path.join(root, "sessions"));
  } catch {
    names = [];
  }
  for (const name of names.filter((candidate) => candidate.endsWith(".jsonl"))) {
    raw[`sessions/${name}`] = await readFile(path.join(root, "sessions", name), "utf8").catch(() => "");
  }

  const idMap = new Map();
  const sanitized = sanitizeCwd(root);
  return Object.fromEntries(
    Object.entries(raw)
      .sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0))
      .map(([relative, text]) => [
        relative.split(sanitized).join(ROOT_PLACEHOLDER),
        normalizeTreeText(text, root, idMap, relative.startsWith("sessions/")),
      ]),
  );
}

// ---- write / record ----

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ rootPlaceholder: ROOT_PLACEHOLDER, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} import-extra cases to meowcode-rs/fixtures/import-extra`);
}

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree)) {
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    await writeFile(target, content, "utf8");
  }
}

async function record() {
  const table = JSON.parse(await readFile(path.join(fixturesDir, "cases.json"), "utf8"));
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of table.cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-import-extra-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await mkdir(path.join(root, "workspace"), { recursive: true });
      await materialize(root, testCase.tree ?? {});
      const sessionsDir = path.join(root, "sessions");
      const plan = await dataImport.planImport(root, sessionsDir, testCase.appId, testCase.groups);
      const recording = { plan: plan.map((item) => planItemText(item, root)) };
      if (testCase.apply) {
        const items = plan.filter((entry) => entry.group === testCase.apply.group);
        const item = items[testCase.apply.index];
        if (!item) throw new Error(`${testCase.name}: no ${testCase.apply.group} item to apply`);
        const result = await dataImport.applyImportItem(
          root,
          sessionsDir,
          path.join(root, "workspace"),
          item,
        );
        recording.applied = JSON.stringify(normalizeValue(result, root));
      }
      recording.tree = await readTree(root);
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(recording, null, 2)}\n`,
        "utf8",
      );
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${table.cases.length} import-extra cases from the Node functions to meowcode-rs/fixtures/import-extra/node`,
  );
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-import-extra-contract.mjs <write|record>");
  process.exitCode = 1;
}
