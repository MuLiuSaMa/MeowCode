#!/usr/bin/env node
/**
 * AI 自建技能 / 插件宿主的契约 fixtures（`meowcode-rs/fixtures/extensions/`）。
 *
 *   node scripts/rust-extensions-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-extensions-contract.mjs record   用 Node 真实实现逐条跑，把结果录到
 *                                                      `node/<name>.json`（先 `pnpm build:agent`）
 *   node scripts/rust-extensions-contract.mjs check    重跑一遍并与录制比对（改了 Node 语义时用）
 *   node scripts/rust-extensions-contract.mjs record skill.create   只录名字匹配的用例（调试用）
 *
 * `src/server/extensions.ts` 不是 HTTP 路由：它是 `create_plugin` / `create_skill` 两个内置
 * 工具背后的宿主（`createExtensionHost`），没有状态码，只有函数返回值。所以这里录的是
 * **真实函数**的结果（`JSON.stringify` 原文，键序是契约）、落盘后的完整文件树（含内容）、
 * `onSkillCreated` 次数与 `onPluginsChanged` 的入参序列。
 *
 * 归一化只有两类，其余字节原样比对：
 *  - 临时根目录 → `<root>`，路径分隔符 → `/`（只对结果里的字符串，且只在确实以根开头时）；
 *  - ISO 时间戳 → `<ts>`（manual 标记的 `addedAt`、AI 标记的 `createdAt`）。
 *
 * 已知不覆盖：`client` 的 JS 语法预检。Node 用 V8 的 `new Function` 报错，Rust 侧没有
 * JS 引擎（宿主接口留了 `validate_client` 钩子），这条分支的文案无法逐字节复刻。
 */
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "extensions");
const nodeDir = path.join(fixturesDir, "node");
const casesPath = path.join(fixturesDir, "cases.json");
const ROOT_PLACEHOLDER = "<root>";
const TS_PLACEHOLDER = "<ts>";

const PLUGIN_CODE = `export default (api) => {
  api.registerTool({
    name: "word_count",
    description: "统计字数",
    parameters: { type: "object", properties: {} },
    execute: async () => ({ ok: true, output: "1" }),
  });
};`;

const RPC_CODE = `export default (api) => {
  api.registerRpc("ping", async () => "pong");
};`;

const CLIENT_CODE = `return { apply(ctx) {
  return ctx.slots.register("session.header.actions", { id: "hello", order: 1 }, () => null);
} };`;

const PANEL_HTML = "<!doctype html><html><body><h1>面板</h1></body></html>";

const MANUAL_SKILL = (id) =>
  JSON.stringify({ id, type: "skill", target: `skills/${id}`, addedAt: "2026-01-01T00:00:00.000Z" });
const MANUAL_PLUGIN = (id) =>
  JSON.stringify({ id, type: "plugin", target: `plugins/${id}`, addedAt: "2026-01-01T00:00:00.000Z" });

const skill = (extra = {}) => ({
  id: "demo-skill",
  name: "示例技能",
  description: "演示用技能",
  body: "# 步骤\n1. 做一件事",
  ...extra,
});

const plugin = (extra = {}) => ({
  id: "demo-plugin",
  name: "示例插件",
  description: "演示用插件",
  code: PLUGIN_CODE,
  ...extra,
});

const cases = [
  // ------------------------------------------------------------------ 技能：成功路径
  {
    name: "skill.create.basic",
    op: "skill",
    input: skill(),
  },
  {
    name: "skill.create.defaults",
    op: "skill",
    input: { id: "quick-note", description: "随手记一条", body: "  正文  ", always: true },
  },
  {
    name: "skill.create.bom-crlf-and-one-line",
    op: "skill",
    input: {
      id: "  bom-id  ",
      name: "\uFEFF  标题 \r\n 第二行  ",
      description: "描述\r\n换行",
      body: "\uFEFF# 标题\r\n正文",
      always: "yes",
    },
  },
  {
    name: "skill.create.name-truncated-to-80-utf16-units",
    op: "skill",
    input: skill({ name: "😀".repeat(50) }),
  },
  {
    name: "skill.create.name-falls-back-to-id",
    op: "skill",
    input: { id: "fallback", name: "   ", description: "描述", body: "正文" },
  },

  // ------------------------------------------------------------------ 技能：校验失败
  {
    name: "skill.create.id-empty",
    op: "skill",
    input: skill({ id: "" }),
  },
  {
    name: "skill.create.id-uppercase",
    op: "skill",
    input: skill({ id: "Upper-Case" }),
  },
  {
    name: "skill.create.id-leading-hyphen",
    op: "skill",
    input: skill({ id: "-lead" }),
  },
  {
    name: "skill.create.id-too-long",
    op: "skill",
    input: skill({ id: "a".repeat(65) }),
  },
  {
    name: "skill.create.id-not-a-string",
    op: "skill",
    input: skill({ id: 42 }),
  },
  {
    name: "skill.create.id-path-traversal",
    op: "skill",
    input: skill({ id: "../evil" }),
  },
  {
    name: "skill.create.description-missing",
    op: "skill",
    input: skill({ description: "   " }),
  },
  {
    name: "skill.create.description-too-long",
    op: "skill",
    input: skill({ description: "字".repeat(201) }),
  },
  {
    name: "skill.create.body-missing",
    op: "skill",
    input: skill({ body: " \n " }),
  },
  {
    name: "skill.create.body-too-long",
    op: "skill",
    input: skill({ body: "a".repeat(20_001) }),
  },
  {
    name: "skill.create.quoted-description",
    op: "skill",
    input: skill({ description: 'say "hi"' }),
  },

  // ------------------------------------------------------------------ 技能：覆盖规则
  {
    name: "skill.create.existing-foreign-is-refused",
    op: "skill",
    input: skill({ id: "taken" }),
    tree: {
      ".meowcode/skills/taken/SKILL.md": "---\nname: taken\ndescription: hand\n---\n",
    },
  },
  {
    name: "skill.create.overwrite-manual-marker",
    op: "skill",
    input: skill({ id: "mine", description: "v2", body: "two" }),
    tree: {
      ".meowcode/skills/mine/SKILL.md": "---\nname: mine\ndescription: v1\n---\n\none\n",
      ".meowcode/.marketplace/manual-skill-mine.json": MANUAL_SKILL("mine"),
    },
  },
  {
    name: "skill.create.market-marker-blocks-overwrite",
    op: "skill",
    input: skill({ id: "market" }),
    tree: {
      ".meowcode/skills/market/SKILL.md": "---\nname: market\ndescription: market\n---\n",
      ".meowcode/.marketplace/manual-skill-market.json": MANUAL_SKILL("market"),
      ".meowcode/.marketplace/skill-market.json": JSON.stringify({ id: "market", type: "skill" }),
    },
  },

  // ------------------------------------------------------------------ 插件：成功路径
  {
    name: "plugin.create.basic",
    op: "plugin",
    input: plugin(),
  },
  {
    name: "plugin.create.version-default",
    op: "plugin",
    input: plugin({ version: "  " }),
  },
  {
    name: "plugin.create.version-trimmed",
    op: "plugin",
    input: plugin({ version: "  1.2.3-beta  " }),
  },
  {
    name: "plugin.create.permissions-dedup",
    op: "plugin",
    input: plugin({ permissions: ["tools", "tools", "ui"] }),
  },
  {
    name: "plugin.create.permissions-inferred-rpc",
    op: "plugin",
    input: plugin({ code: RPC_CODE, permissions: ["tools"] }),
  },
  {
    name: "plugin.create.with-client",
    op: "plugin",
    input: plugin({ client: CLIENT_CODE, permissions: ["tools"] }),
  },
  {
    name: "plugin.create.with-panel",
    op: "plugin",
    input: plugin({ panel: PANEL_HTML }),
  },
  {
    name: "plugin.create.client-and-panel",
    op: "plugin",
    input: plugin({ client: CLIENT_CODE, panel: PANEL_HTML, permissions: [] }),
  },
  {
    name: "plugin.create.tool-names-from-reload",
    op: "plugin",
    input: plugin({ id: "with-tools" }),
    reload: [{ toolNames: ["word_count", "second_tool"] }],
  },
  {
    name: "plugin.create.empty-tool-names-are-omitted",
    op: "plugin",
    input: plugin({ id: "empty-tools" }),
    reload: [{ toolNames: [] }],
  },

  // ------------------------------------------------------------------ 插件：校验失败
  {
    name: "plugin.create.id-not-a-string",
    op: "plugin",
    input: plugin({ id: null }),
  },
  {
    name: "plugin.create.name-missing",
    op: "plugin",
    input: plugin({ name: "" }),
  },
  {
    name: "plugin.create.description-missing",
    op: "plugin",
    input: plugin({ description: "  " }),
  },
  {
    name: "plugin.create.code-missing",
    op: "plugin",
    input: plugin({ code: " \n " }),
  },
  {
    name: "plugin.create.code-too-long",
    op: "plugin",
    input: plugin({ code: "a".repeat(200_001) }),
  },
  {
    name: "plugin.create.version-invalid",
    op: "plugin",
    input: plugin({ version: "1 2" }),
  },
  {
    name: "plugin.create.version-too-long",
    op: "plugin",
    input: plugin({ version: "a".repeat(33) }),
  },
  {
    name: "plugin.create.no-export-default",
    op: "plugin",
    input: plugin({ code: "const x = 1;" }),
  },
  {
    name: "plugin.create.permissions-not-an-array",
    op: "plugin",
    input: plugin({ permissions: "tools" }),
  },
  {
    name: "plugin.create.permissions-unknown-string",
    op: "plugin",
    input: plugin({ permissions: ["tools", "nope"] }),
  },
  {
    name: "plugin.create.permissions-non-string",
    op: "plugin",
    input: plugin({ permissions: ["tools", 5] }),
  },
  {
    name: "plugin.create.builtin-id",
    op: "plugin",
    input: plugin({ id: "extension-authoring" }),
  },
  {
    name: "plugin.create.existing-foreign-is-refused",
    op: "plugin",
    input: plugin({ id: "taken" }),
    tree: {
      ".meowcode/plugins/taken/index.ts": "export default () => {};\n",
      ".meowcode/plugins/taken/plugin.json": JSON.stringify({ id: "taken", version: "1.0.0" }),
    },
  },

  // ------------------------------------------------------------------ 插件：覆盖与回滚
  {
    name: "plugin.create.overwrite-manual-marker-migrates-legacy-file",
    op: "plugin",
    input: plugin({ id: "mine", description: "v2" }),
    tree: {
      ".meowcode/plugins/mine/index.ts": "export default () => {};\n",
      ".meowcode/plugins/mine/plugin.json": JSON.stringify({ id: "mine", version: "1.0.0" }),
      ".meowcode/plugins/mine.ts": "export default () => {};\n",
      ".meowcode/.marketplace/manual-plugin-mine.json": MANUAL_PLUGIN("mine"),
    },
  },
  {
    name: "plugin.create.reload-error-rolls-back",
    op: "plugin",
    input: plugin({ id: "broken" }),
    reload: [{ error: "boom" }, {}],
  },
  {
    name: "plugin.create.reload-throw-rolls-back",
    op: "plugin",
    input: plugin({ id: "throws" }),
    reload: [{ throw: "kaboom" }, {}],
  },
];

// ---------------------------------------------------------------------------
// 执行与录制
// ---------------------------------------------------------------------------

async function loadHost() {
  const module = await import(pathToFileURL(path.join(repoRoot, "dist", "server", "extensions.js")).href);
  if (typeof module.createExtensionHost !== "function") {
    throw new Error("dist 里没有 createExtensionHost：先 pnpm build:agent");
  }
  return module.createExtensionHost;
}

async function runCase(createExtensionHost, testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-ext-contract-"));
  try {
    for (const dir of testCase.dirs ?? []) {
      await mkdir(path.join(root, dir), { recursive: true });
    }
    for (const [rel, content] of Object.entries(testCase.tree ?? {})) {
      const target = path.join(root, rel);
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, content, "utf8");
    }

    let skillCalls = 0;
    const reloadIds = [];
    const reloads = [...(testCase.reload ?? [])];
    const host = createExtensionHost({
      homeDir: root,
      onSkillCreated: () => {
        skillCalls += 1;
      },
      onPluginsChanged: async (id) => {
        reloadIds.push(id);
        const next = reloads.length > 0 ? reloads.shift() : {};
        if (next.throw !== undefined) throw new Error(next.throw);
        return next;
      },
    });

    const input = testCase.input ?? {};
    const result =
      testCase.op === "plugin" ? await host.createPlugin(input) : await host.createSkill(input);

    return {
      result: normalizeResult(result, root),
      tree: await collectTree(root),
      skillCalls,
      reloadIds,
    };
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

async function collectTree(root) {
  const files = {};
  const walk = async (dir, prefix) => {
    const entries = await readdir(dir, { withFileTypes: true });
    entries.sort((left, right) => (left.name < right.name ? -1 : left.name > right.name ? 1 : 0));
    for (const entry of entries) {
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) await walk(full, rel);
      else files[rel] = await readFile(full, "utf8");
    }
  };
  await walk(root, "");
  return files;
}

/** 结果里的绝对路径：只在字符串确实以临时根开头时替换，并统一成正斜杠。 */
function normalizeString(value, root) {
  const native = root;
  const forward = root.split(path.sep).join("/");
  let text = value;
  if (text.startsWith(native)) {
    text = `${ROOT_PLACEHOLDER}${text.slice(native.length).split("\\").join("/")}`;
  } else if (text.startsWith(forward)) {
    text = `${ROOT_PLACEHOLDER}${text.slice(forward.length)}`;
  }
  return text.replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g, TS_PLACEHOLDER);
}

function normalizeResult(result, root) {
  return JSON.stringify(normalizeValue(result, root));
}

function normalizeValue(value, root) {
  if (typeof value === "string") return normalizeString(value, root);
  if (Array.isArray(value)) return value.map((item) => normalizeValue(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, normalizeValue(item, root)]),
    );
  }
  return value;
}

function normalizeTree(tree) {
  return Object.fromEntries(
    Object.entries(tree).map(([key, content]) => [
      key,
      content.replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g, TS_PLACEHOLDER),
    ]),
  );
}

async function writeCases() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(casesPath, `${JSON.stringify({ cases }, null, 2)}\n`, "utf8");
  console.log(`wrote ${cases.length} cases → ${path.relative(repoRoot, casesPath)}`);
}

async function record(selector) {
  const createExtensionHost = await loadHost();
  const table = selector ? cases.filter((item) => item.name.includes(selector)) : cases;
  if (table.length === 0) throw new Error(`没有匹配 "${selector}" 的用例`);
  await mkdir(nodeDir, { recursive: true });
  for (const testCase of table) {
    const recording = await runCase(createExtensionHost, testCase);
    const payload = {
      result: recording.result,
      tree: normalizeTree(recording.tree),
      skillCalls: recording.skillCalls,
      reloadIds: recording.reloadIds,
    };
    await writeFile(
      path.join(nodeDir, `${testCase.name}.json`),
      `${JSON.stringify(payload, null, 2)}\n`,
      "utf8",
    );
    console.log(`recorded ${testCase.name}`);
  }
}

async function check(selector) {
  const { readFile: read } = await import("node:fs/promises");
  const createExtensionHost = await loadHost();
  const table = selector ? cases.filter((item) => item.name.includes(selector)) : cases;
  let failed = 0;
  for (const testCase of table) {
    const recording = await runCase(createExtensionHost, testCase);
    const actual = {
      result: recording.result,
      tree: normalizeTree(recording.tree),
      skillCalls: recording.skillCalls,
      reloadIds: recording.reloadIds,
    };
    const expected = JSON.parse(await read(path.join(nodeDir, `${testCase.name}.json`), "utf8"));
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
      failed += 1;
      console.error(`MISMATCH ${testCase.name}`);
      continue;
    }
    console.log(`ok ${testCase.name}`);
  }
  if (failed > 0) {
    console.error(`${failed} case(s) drifted from the recording`);
    process.exitCode = 1;
  }
}

const [command, selector] = process.argv.slice(2);
if (command === "write") await writeCases();
else if (command === "record") await record(selector);
else if (command === "check") await check(selector);
else {
  console.error("usage: node scripts/rust-extensions-contract.mjs <write|record|check> [name-filter]");
  process.exitCode = 2;
}
