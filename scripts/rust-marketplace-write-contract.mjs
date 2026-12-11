#!/usr/bin/env node
/**
 * 市场写路由的契约 fixtures（`meowcode-rs/fixtures/marketplace-write/`）：八条写路由
 * `POST /marketplace/install`、`uninstall`、`community/install`、`thirdparty/install`、
 * `manual/import`、`manual/mcp`、`manual/mcp-toggle`、`mcp/remove`。
 *
 *   node scripts/rust-marketplace-write-contract.mjs write    重新生成用例表 `cases.json`
 *   node scripts/rust-marketplace-write-contract.mjs record   用 Node 服务端逐个跑用例，把响应与
 *                                                              **请求之后的文件树**录到 `node/<name>.json`
 *   node scripts/rust-marketplace-write-contract.mjs record <name-filter>   只录匹配的几条
 *
 * 与读路由契约（`scripts/rust-marketplace-contract.mjs`）的分工：那一份守列表 / 详情，这一份守
 * 写——写路径除了响应还要比**盘上的结果**：安装标记、`.meowcode/skills`、plugin 目录、`mcp.json`
 * 的写入口径（键序、`{ ...config, mcpServers }` 的合并位置、紧凑 JSON 无结尾换行）全都只体现在树上。
 *
 * 钩子这一层：Rust 侧（`meow-server/tests/marketplace_write_contract.rs`）按用例表里的
 * `expectHooks` 断言帧——写成功恰好一帧 `plugins_changed`、失败零帧。
 *
 * **零真实网络**：社区 / 第三方 / MCP 重连要发的请求全部被
 * `meowcode-rs/fixtures/marketplace-write/fetch-stub.mjs` 桩掉（经 `node --import` 注入）。
 *
 * 每个用例一个全新的 Node 进程 + 一份全新的树：写用例会改盘，社区 / 第三方的内存缓存是模块级的，
 * 复用进程会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符（出现在 body / tree 里时两边各自替换）；`<now>` 是
 * 「当前 ISO 时间」的占位符——标记文件里的 `installedAt` / `addedAt` 与社区磁盘缓存的 `cachedAt`
 * 每次都不同，比对前统一换成占位符。
 */
import { createHash } from "node:crypto";
import { execFileSync, fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "marketplace-write");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");
const stubScript = path.join(fixturesDir, "fetch-stub.mjs");

const TOKEN = "marketplace-write-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const NOW_PLACEHOLDER = "<now>";

/** 树里要比对的几层（会话目录、worktrees 与桩文件不属于磁盘契约）。 */
const SCOPES = [".meowcode", "bundles", "sources", "outside"];

const HOME_MARKERS = ".meowcode/.marketplace";

// ---------------------------------------------------------------------------
// 官方 bundles
// ---------------------------------------------------------------------------

const index = (items) =>
  JSON.stringify({ version: 1, generatedAt: "2026-01-01T00:00:00Z", items });

const skillItem = (extra = {}) => ({
  id: "demo-skill",
  type: "skill",
  name: "Demo",
  description: "A demo skill",
  category: "效率提升",
  source: "builtin",
  tags: [],
  version: "1.0.0",
  entry: "skills/demo-skill",
  entryKind: "dir",
  ...extra,
});

const pluginItem = (extra = {}) => ({
  id: "demo-plugin",
  type: "plugin",
  name: "Demo Plugin",
  description: "A demo plugin",
  category: "开发工具",
  source: "metis",
  tags: [],
  version: "1.0.0",
  entry: "plugins/demo-plugin.ts",
  entryKind: "file",
  ...extra,
});

const mcpItem = (extra = {}) => ({
  id: "demo-mcp",
  type: "mcp",
  name: "Demo MCP",
  description: "A demo mcp",
  category: "开发工具",
  source: "trae",
  tags: [],
  version: "1.0.0",
  entry: "mcp/demo-mcp.json",
  entryKind: "file",
  ...extra,
});

const SKILL_MD = "---\nname: demo-skill\ndescription: A demo skill\n---\n正文\n\n第二段\n";

/** 常规 bundles 树：三个条目。 */
const bundles = (items, extra = {}) => ({
  "bundles/skills/demo-skill/SKILL.md": SKILL_MD,
  "bundles/skills/demo-skill/reference.md": "官方参考\n",
  "bundles/plugins/demo-plugin.ts": "export default () => {};\n",
  "bundles/mcp/demo-mcp.json": JSON.stringify({
    description: "demo mcp",
    server: { url: "https://mcp.example.com/sse", headers: { A: "b" } },
  }),
  "bundles/index.json": index(items),
  ...extra,
});

const ALL_ITEMS = [skillItem(), pluginItem(), mcpItem()];

// ---------------------------------------------------------------------------
// 社区树（GitCode 收录仓库）
// ---------------------------------------------------------------------------

const SKILL_META = {
  id: "demo-skill",
  type: "skill",
  name: "社区技能",
  description: "社区技能示例",
  category: "效率提升",
  tags: ["社区"],
  version: "1.0.0",
  author: "someone",
};
const PLUGIN_META = {
  id: "demo-plugin",
  type: "plugin",
  name: "社区插件",
  description: "社区插件示例",
  category: "开发工具",
  tags: [],
  version: "2.0.0",
};
const MCP_META = {
  id: "demo-mcp",
  type: "mcp",
  name: "社区 MCP",
  description: "社区 MCP 示例",
  category: "开发工具",
  tags: [],
  version: "1.0.0",
  server: { url: "https://mcp.example.com/community" },
  requiresEnv: ["MEOWCODE_DEMO_TOKEN"],
};

const communityBlobs = () => [
  { path: "skills/demo-skill/item.json", body: JSON.stringify(SKILL_META) },
  { path: "skills/demo-skill/SKILL.md", body: "---\nname: demo-skill\n---\n社区正文\n" },
  { path: "skills/demo-skill/reference.md", body: "社区参考\n" },
  { path: "plugins/demo-plugin/item.json", body: JSON.stringify(PLUGIN_META) },
  { path: "plugins/demo-plugin/demo-plugin.ts", body: "export default () => {};\n" },
  { path: "mcp/demo-mcp/item.json", body: JSON.stringify(MCP_META) },
];

const STUB_HOSTS = [
  "api.gitcode.com",
  "raw.gitcode.com",
  "clawhub.ai",
  "api.skillhub.cn",
  "mcp.example.com",
];

/** 社区桩：树 + 每个 blob 一条规则（按 sha 定位）+ MCP 重连兜底。 */
function communityStub(blobs = communityBlobs(), treeResponses) {
  return {
    hosts: STUB_HOSTS,
    rules: [
      {
        match: "/git/trees/main",
        responses: treeResponses ?? [
          {
            status: 200,
            body: JSON.stringify({
              tree: blobs.map((blob, index) => ({
                type: "blob",
                path: blob.path,
                sha: `sha-${index}`,
              })),
            }),
          },
        ],
      },
      ...blobs.map((blob, index) => ({
        match: `/blobs/sha-${index}/`,
        responses: [{ status: 200, body: blob.body }],
      })),
      { match: "mcp.example.com", responses: [{ status: 500 }] },
    ],
  };
}

// ---------------------------------------------------------------------------
// 第三方（ClawHub / SkillHub）
// ---------------------------------------------------------------------------

const sha256 = (text) => createHash("sha256").update(text, "utf-8").digest("hex");

const TP_SKILL_MD = "---\nname: demo-skill\n---\n第三方正文\n";
const TP_REFERENCE = "第三方参考\n";

/** ClawHub：详情 + 版本文件清单 + 文件内容（带 sha256）。 */
function clawhubStub({ files, checksum } = {}) {
  const list = files ?? [
    { path: "SKILL.md", size: Buffer.byteLength(TP_SKILL_MD), sha256: checksum ?? sha256(TP_SKILL_MD) },
    { path: "reference.md", size: Buffer.byteLength(TP_REFERENCE), sha256: sha256(TP_REFERENCE) },
  ];
  const contents = { "SKILL.md": TP_SKILL_MD, "reference.md": TP_REFERENCE };
  return {
    hosts: STUB_HOSTS,
    rules: [
      ...list.map((file) => ({
        match: `/api/v1/skills/demo-skill/file?path=${file.path}`,
        responses: [{ status: 200, body: contents[file.path] ?? "" }],
      })),
      {
        match: "/api/v1/skills/demo-skill/versions/",
        responses: [
          { status: 200, body: JSON.stringify({ version: { version: "1.0.0", files: list } }) },
        ],
      },
      {
        match: "/api/v1/skills/demo-skill",
        responses: [
          {
            status: 200,
            body: JSON.stringify({
              skill: {
                slug: "demo-skill",
                displayName: "Demo",
                summary: "第三方技能",
                latestVersion: { version: "1.0.0" },
              },
              latestVersion: { version: "1.0.0" },
            }),
          },
        ],
      },
      { match: "mcp.example.com", responses: [{ status: 500 }] },
    ],
  };
}

/** SkillHub：详情 + 文件清单（不带 sha256）+ 文件内容。 */
function skillhubStub() {
  return {
    hosts: STUB_HOSTS,
    rules: [
      {
        match: "/api/v1/skills/demo-skill/file?path=SKILL.md",
        responses: [{ status: 200, body: TP_SKILL_MD }],
      },
      {
        match: "/api/v1/skills/demo-skill/file?path=reference.md",
        responses: [{ status: 200, body: TP_REFERENCE }],
      },
      {
        match: "/api/v1/skills/demo-skill/files",
        responses: [
          {
            status: 200,
            body: JSON.stringify({
              files: [
                { path: "SKILL.md", size: Buffer.byteLength(TP_SKILL_MD) },
                { path: "reference.md", size: Buffer.byteLength(TP_REFERENCE) },
              ],
            }),
          },
        ],
      },
      {
        match: "/api/v1/skills/demo-skill",
        responses: [
          {
            status: 200,
            body: JSON.stringify({
              skill: { slug: "demo-skill", name: "Demo", version: "1.0.0" },
            }),
          },
        ],
      },
      { match: "mcp.example.com", responses: [{ status: 500 }] },
    ],
  };
}

// ---------------------------------------------------------------------------
// 手动导入的源
// ---------------------------------------------------------------------------

const SOURCES = {
  "sources/skill-dir/SKILL.md": "---\nname: skill-dir\ndescription: 手动导入的技能\n---\n正文\n",
  "sources/skill-dir/reference.md": "参考\n",
  "sources/plugin-dir/index.ts": "export default () => {};\n",
  "sources/plugin-dir/package.json": JSON.stringify({ name: "plugin-dir" }),
  "sources/plugin-dir/node_modules/dep/index.js": "module.exports = {};\n",
  "sources/plugin-dir/.git/config": "[core]\n",
  "sources/plugin-file.ts": "export default () => {};\n",
  "sources/not-a-plugin.txt": "文本\n",
};

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const post = (pathname, body) => ({ path: pathname, body });

const cases = [
  // ---- POST /marketplace/install ----
  {
    name: "install.skill",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "install.plugin",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "demo-plugin", type: "plugin" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "install.mcp",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "demo-mcp", type: "mcp" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "install.skill-overwrites-the-directory",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS, {
      ".meowcode/skills/demo-skill/SKILL.md": "旧正文\n",
      ".meowcode/skills/demo-skill/stale.md": "该被删掉\n",
    }),
    steps: [post("/marketplace/install", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "install.mcp-overwrites-the-entry",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS, {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-mcp": { command: "old" }, other: { url: "https://mcp.example.com/other" } },
      }),
    }),
    steps: [post("/marketplace/install", { id: "demo-mcp", type: "mcp" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "install.mcp-into-a-missing-config",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "demo-mcp", type: "mcp" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "install.blank-id",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "   ", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "install.missing-id",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { type: "skill" })],
    expectHooks: [],
  },
  {
    name: "install.invalid-type",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "demo-skill", type: "bundle" })],
    expectHooks: [],
  },
  {
    name: "install.invalid-id",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "../evil", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "install.not-found",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "ghost", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "install.type-mismatch",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS),
    steps: [post("/marketplace/install", { id: "demo-skill", type: "plugin" })],
    expectHooks: [],
  },
  {
    name: "install.malformed-mcp-bundle",
    bundles: "bundles",
    tree: bundles(ALL_ITEMS, {
      "bundles/mcp/demo-mcp.json": JSON.stringify({ description: "没有 server" }),
    }),
    steps: [post("/marketplace/install", { id: "demo-mcp", type: "mcp" })],
    expectHooks: [],
  },
  {
    name: "install.without-bundles",
    tree: {},
    steps: [post("/marketplace/install", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },

  // ---- POST /marketplace/uninstall ----
  {
    name: "uninstall.skill",
    tree: {
      ".meowcode/skills/demo-skill/SKILL.md": "正文\n",
      ".meowcode/skills/keep/SKILL.md": "留下\n",
      [`${HOME_MARKERS}/skill-demo-skill.json`]: JSON.stringify({
        id: "demo-skill",
        type: "skill",
        source: "builtin",
        installedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/uninstall", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "uninstall.plugin",
    tree: {
      ".meowcode/plugins/demo-plugin.ts": "export default () => {};\n",
      [`${HOME_MARKERS}/plugin-demo-plugin.json`]: JSON.stringify({
        id: "demo-plugin",
        type: "plugin",
        source: "metis",
        installedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/uninstall", { id: "demo-plugin", type: "plugin" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "uninstall.mcp",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: {
          "demo-mcp": { url: "https://mcp.example.com/sse" },
          other: { url: "https://mcp.example.com/other" },
        },
      }),
      [`${HOME_MARKERS}/mcp-demo-mcp.json`]: JSON.stringify({
        id: "demo-mcp",
        type: "mcp",
        source: "trae",
        installedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/uninstall", { id: "demo-mcp", type: "mcp" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "uninstall.manual-marker-target",
    tree: {
      ".meowcode/plugins/manual-plugin/index.ts": "export default () => {};\n",
      [`.meowcode/.marketplace/manual-plugin-manual-plugin.json`]: JSON.stringify({
        id: "manual-plugin",
        type: "plugin",
        target: "plugins/manual-plugin",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/uninstall", { id: "manual-plugin", type: "plugin" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "uninstall.manual-target-escapes",
    tree: {
      "outside/leaked.md": "不该被删掉\n",
      [`.meowcode/.marketplace/manual-skill-leak.json`]: JSON.stringify({
        id: "leak",
        type: "skill",
        target: "../outside",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/uninstall", { id: "leak", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "uninstall.not-managed",
    tree: { ".meowcode/skills/demo-skill/SKILL.md": "手放的，不该动\n" },
    steps: [post("/marketplace/uninstall", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "uninstall.missing-id",
    tree: {},
    steps: [post("/marketplace/uninstall", { type: "skill" })],
    expectHooks: [],
  },
  {
    name: "uninstall.invalid-id",
    tree: {},
    steps: [post("/marketplace/uninstall", { id: "../evil", type: "skill" })],
    expectHooks: [],
  },

  // ---- POST /marketplace/community/install ----
  {
    name: "community.install.skill",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "community.install.plugin",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "demo-plugin", type: "plugin" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "community.install.mcp",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "demo-mcp", type: "mcp" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "community.install.skill-keeps-existing-files",
    tree: { ".meowcode/skills/demo-skill/extra.md": "已经有的\n" },
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "demo-skill", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "community.install.not-found",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "ghost", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "community.install.type-mismatch",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "demo-skill", type: "plugin" })],
    expectHooks: [],
  },
  {
    name: "community.install.invalid-id",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { id: "../evil", type: "skill" })],
    expectHooks: [],
  },
  {
    name: "community.install.missing-id",
    tree: {},
    stub: communityStub(),
    steps: [post("/marketplace/community/install", { type: "skill" })],
    expectHooks: [],
  },

  // ---- POST /marketplace/thirdparty/install ----
  {
    name: "thirdparty.install.clawhub",
    tree: {},
    stub: clawhubStub(),
    steps: [post("/marketplace/thirdparty/install", { id: "clawhub-demo-skill" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.skillhub",
    tree: {},
    stub: skillhubStub(),
    steps: [post("/marketplace/thirdparty/install", { id: "skillhub-demo-skill" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.overwrites",
    tree: { ".meowcode/skills/clawhub-demo-skill/stale.md": "该被删掉\n" },
    stub: clawhubStub(),
    steps: [post("/marketplace/thirdparty/install", { id: "clawhub-demo-skill" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.checksum-mismatch",
    tree: {},
    stub: clawhubStub({ checksum: "0".repeat(64) }),
    steps: [post("/marketplace/thirdparty/install", { id: "clawhub-demo-skill" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.no-file-list",
    tree: {},
    stub: clawhubStub({ files: [] }),
    steps: [post("/marketplace/thirdparty/install", { id: "clawhub-demo-skill" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.invalid-id",
    tree: {},
    stub: clawhubStub(),
    steps: [post("/marketplace/thirdparty/install", { id: "../evil" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.unknown-source",
    tree: {},
    stub: clawhubStub(),
    steps: [post("/marketplace/thirdparty/install", { id: "demo-skill" })],
    expectHooks: [],
  },
  {
    name: "thirdparty.install.missing-id",
    tree: {},
    stub: clawhubStub(),
    steps: [post("/marketplace/thirdparty/install", {})],
    expectHooks: [],
  },

  // ---- POST /marketplace/manual/import ----
  {
    name: "manual.import.skill-directory",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/skill-dir`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.skill-md-file",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/skill-dir/SKILL.md`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.plugin-file",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "plugin",
        path: `${ROOT_PLACEHOLDER}/sources/plugin-file.ts`,
      }),
    ],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.import.plugin-directory",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "plugin",
        path: `${ROOT_PLACEHOLDER}/sources/plugin-dir`,
      }),
    ],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.import.skill-without-skill-md",
    tree: { "sources/bare/readme.md": "没有 SKILL.md\n" },
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/bare`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.plugin-directory-without-index",
    tree: { "sources/no-index/readme.md": "x\n" },
    steps: [
      post("/marketplace/manual/import", {
        type: "plugin",
        path: `${ROOT_PLACEHOLDER}/sources/no-index`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.plugin-file-with-bad-extension",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "plugin",
        path: `${ROOT_PLACEHOLDER}/sources/not-a-plugin.txt`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.source-missing",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/nope`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.missing-path",
    tree: SOURCES,
    steps: [post("/marketplace/manual/import", { type: "skill" })],
    expectHooks: [],
  },
  {
    name: "manual.import.invalid-type",
    tree: SOURCES,
    steps: [
      post("/marketplace/manual/import", {
        type: "mcp",
        path: `${ROOT_PLACEHOLDER}/sources/skill-dir`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.conflict-with-the-marketplace",
    tree: {
      ...SOURCES,
      [`${HOME_MARKERS}/skill-skill-dir.json`]: JSON.stringify({
        id: "skill-dir",
        type: "skill",
        source: "builtin",
        installedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/skill-dir`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.conflict-with-mine",
    tree: {
      ...SOURCES,
      [`.meowcode/.marketplace/manual-skill-skill-dir.json`]: JSON.stringify({
        id: "skill-dir",
        type: "skill",
        target: "skills/skill-dir",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/skill-dir`,
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.import.conflict-with-a-hand-placed-directory",
    tree: {
      ...SOURCES,
      ".meowcode/skills/skill-dir/keep.md": "手放的\n",
    },
    steps: [
      post("/marketplace/manual/import", {
        type: "skill",
        path: `${ROOT_PLACEHOLDER}/sources/skill-dir`,
      }),
    ],
    expectHooks: [],
  },

  // ---- POST /marketplace/manual/mcp ----
  {
    name: "manual.mcp.save",
    tree: {},
    steps: [
      post("/marketplace/manual/mcp", {
        id: "demo-manual",
        server: { url: "https://mcp.example.com/manual", headers: { A: "b" } },
      }),
    ],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.mcp.save-into-an-existing-config",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        other: "保留",
        mcpServers: { other: { url: "https://mcp.example.com/other" } },
      }),
    },
    steps: [
      post("/marketplace/manual/mcp", {
        id: "demo-manual",
        server: { command: "node", args: ["server.js"] },
      }),
    ],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.mcp.overwrite-a-manual-entry",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-manual": { url: "https://mcp.example.com/old" } },
      }),
      [`.meowcode/.marketplace/manual-mcp-demo-manual.json`]: JSON.stringify({
        id: "demo-manual",
        type: "mcp",
        target: "mcp.json",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [
      post("/marketplace/manual/mcp", {
        id: "demo-manual",
        server: { url: "https://mcp.example.com/new" },
      }),
    ],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.mcp.missing-server",
    tree: {},
    steps: [post("/marketplace/manual/mcp", { id: "demo-manual" })],
    expectHooks: [],
  },
  {
    name: "manual.mcp.server-is-an-array",
    tree: {},
    steps: [post("/marketplace/manual/mcp", { id: "demo-manual", server: [] })],
    expectHooks: [],
  },
  {
    name: "manual.mcp.needs-url-or-command",
    tree: {},
    steps: [post("/marketplace/manual/mcp", { id: "demo-manual", server: { args: [] } })],
    expectHooks: [],
  },
  {
    name: "manual.mcp.conflict-with-the-marketplace",
    tree: {
      [`${HOME_MARKERS}/mcp-demo-manual.json`]: JSON.stringify({
        id: "demo-manual",
        type: "mcp",
        source: "trae",
        installedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [
      post("/marketplace/manual/mcp", {
        id: "demo-manual",
        server: { url: "https://mcp.example.com/manual" },
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.mcp.conflict-with-a-hand-edited-entry",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-manual": { url: "https://mcp.example.com/hand" } },
      }),
    },
    steps: [
      post("/marketplace/manual/mcp", {
        id: "demo-manual",
        server: { url: "https://mcp.example.com/manual" },
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.mcp.invalid-id",
    tree: {},
    steps: [
      post("/marketplace/manual/mcp", {
        id: "../evil",
        server: { url: "https://mcp.example.com/manual" },
      }),
    ],
    expectHooks: [],
  },
  {
    name: "manual.mcp.missing-id",
    tree: {},
    steps: [post("/marketplace/manual/mcp", { server: { url: "https://x" } })],
    expectHooks: [],
  },

  // ---- POST /marketplace/manual/mcp-toggle ----
  {
    name: "manual.mcp-toggle.on",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-manual": { url: "https://mcp.example.com/manual" } },
      }),
      [`.meowcode/.marketplace/manual-mcp-demo-manual.json`]: JSON.stringify({
        id: "demo-manual",
        type: "mcp",
        target: "mcp.json",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/manual/mcp-toggle", { id: "demo-manual", enabled: true })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.mcp-toggle.off",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-manual": { url: "https://mcp.example.com/manual", enabled: true } },
      }),
      [`.meowcode/.marketplace/manual-mcp-demo-manual.json`]: JSON.stringify({
        id: "demo-manual",
        type: "mcp",
        target: "mcp.json",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/manual/mcp-toggle", { id: "demo-manual", enabled: false })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "manual.mcp-toggle.not-a-manual-entry",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-manual": { url: "https://mcp.example.com/manual" } },
      }),
    },
    steps: [post("/marketplace/manual/mcp-toggle", { id: "demo-manual", enabled: false })],
    expectHooks: [],
  },
  {
    name: "manual.mcp-toggle.missing-from-mcp-json",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: {} }),
      [`.meowcode/.marketplace/manual-mcp-demo-manual.json`]: JSON.stringify({
        id: "demo-manual",
        type: "mcp",
        target: "mcp.json",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/manual/mcp-toggle", { id: "demo-manual", enabled: false })],
    expectHooks: [],
  },
  {
    name: "manual.mcp-toggle.missing-id",
    tree: {},
    steps: [post("/marketplace/manual/mcp-toggle", { enabled: true })],
    expectHooks: [],
  },
  {
    name: "manual.mcp-toggle.enabled-is-not-a-boolean",
    tree: {},
    steps: [post("/marketplace/manual/mcp-toggle", { id: "demo-manual", enabled: "yes" })],
    expectHooks: [],
  },

  // ---- POST /marketplace/mcp/remove ----
  {
    name: "mcp.remove.local-entry",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: {
          "local-one": { url: "https://mcp.example.com/one" },
          "local-two": { command: "node" },
        },
      }),
    },
    steps: [post("/marketplace/mcp/remove", { id: "local-one" })],
    expectHooks: ["plugins_changed"],
  },
  {
    name: "mcp.remove.managed-by-the-marketplace",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-mcp": { url: "https://mcp.example.com/sse" } },
      }),
      [`${HOME_MARKERS}/mcp-demo-mcp.json`]: JSON.stringify({
        id: "demo-mcp",
        type: "mcp",
        source: "trae",
        installedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/mcp/remove", { id: "demo-mcp" })],
    expectHooks: [],
  },
  {
    name: "mcp.remove.manual-entry",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({
        mcpServers: { "demo-manual": { url: "https://mcp.example.com/manual" } },
      }),
      [`.meowcode/.marketplace/manual-mcp-demo-manual.json`]: JSON.stringify({
        id: "demo-manual",
        type: "mcp",
        target: "mcp.json",
        addedAt: "2026-01-01T00:00:00.000Z",
      }),
    },
    steps: [post("/marketplace/mcp/remove", { id: "demo-manual" })],
    expectHooks: [],
  },
  {
    name: "mcp.remove.missing-entry",
    tree: {
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { other: { url: "https://x" } } }),
    },
    steps: [post("/marketplace/mcp/remove", { id: "ghost" })],
    expectHooks: [],
  },
  {
    name: "mcp.remove.missing-id",
    tree: {},
    steps: [post("/marketplace/mcp/remove", {})],
    expectHooks: [],
  },
  {
    name: "mcp.remove.invalid-id",
    tree: {},
    steps: [post("/marketplace/mcp/remove", { id: "../evil" })],
    expectHooks: [],
  },
];

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify(
      {
        token: TOKEN,
        rootPlaceholder: ROOT_PLACEHOLDER,
        nowPlaceholder: NOW_PLACEHOLDER,
        scopes: SCOPES,
        cases: cases.map((testCase) => ({
          name: testCase.name,
          ...(testCase.bundles === undefined ? {} : { bundles: testCase.bundles }),
          tree: testCase.tree ?? {},
          steps: testCase.steps,
          expectHooks: testCase.expectHooks ?? [],
          ...(testCase.stub ? { stub: testCase.stub } : {}),
        })),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} marketplace-write cases to meowcode-rs/fixtures/marketplace-write/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

function buildEnv(root, token, testCase, stubConfigPath) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  const base = {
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
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: ["computer-control"] }),
    MEOWCODE_SELF_LEARNING: "0",
    MEOWCODE_MARKETPLACE_WRITE_STUB: stubConfigPath,
  };
  if (testCase.bundles !== undefined) {
    base.MEOWCODE_MARKETPLACE_DIR = testCase.bundles ? path.join(root, testCase.bundles) : "";
  }
  return base;
}

function startNodeServer(env) {
  const child = fork(serverScript, [], {
    cwd: repoRoot,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
    execArgv: ["--import", pathToFileURL(stubScript).href],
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

/** 关掉服务端；它没在 5s 内自己退出就整棵树杀掉——MCP 重连会让事件循环一直忙。 */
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

const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(root);

/** 在对象里替换占位符，替换完再序列化：Windows 路径的反斜杠不能裸着进 JSON。 */
function substituteDeep(value, root) {
  if (typeof value === "string") return substitute(value, root);
  if (Array.isArray(value)) return value.map((item) => substituteDeep(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, substituteDeep(item, root)]),
    );
  }
  return value;
}

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, substitute(content, root), "utf8");
  }
}

const ISO = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g;

/** 标记里的 `installedAt` / `addedAt`、磁盘缓存的 `cachedAt` 每次都不同：换成占位符再比。 */
function normalizeText(text, root) {
  return text
    .split(root)
    .join(ROOT_PLACEHOLDER)
    .split(root.replace(/\\/g, "\\\\"))
    .join(ROOT_PLACEHOLDER)
    .replace(ISO, NOW_PLACEHOLDER);
}

async function readTree(root) {
  const out = {};
  for (const scope of SCOPES) {
    const base = path.join(root, scope);
    let entries;
    try {
      entries = await readdir(base, { withFileTypes: true });
    } catch {
      continue;
    }
    const walk = async (dir, prefix) => {
      for (const item of await readdir(dir, { withFileTypes: true })) {
        const relative = `${prefix}/${item.name}`;
        const full = path.join(dir, item.name);
        let isDir = item.isDirectory();
        if (item.isSymbolicLink()) {
          try {
            isDir = (await stat(full)).isDirectory();
          } catch {
            isDir = false;
          }
        }
        if (isDir) await walk(full, relative);
        else out[relative] = normalizeText(await readFile(full, "utf8"), root);
      }
    };
    await walk(base, scope);
  }
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

async function record(filter) {
  const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
  if (selected.length === 0) {
    console.error(`no case matches ${filter}`);
    process.exitCode = 1;
    return;
  }
  const recordings = path.join(fixturesDir, "node");
  if (!filter) await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });

  for (const testCase of selected) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-marketplace-write-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase.tree);

      const logFile = path.join(root, "stub-requests.log");
      const stubConfigPath = path.join(root, "stub-config.json");
      await writeFile(
        stubConfigPath,
        JSON.stringify({ log: logFile, ...(testCase.stub ?? { hosts: [], rules: [] }) }),
        "utf8",
      );

      const server = startNodeServer(buildEnv(root, TOKEN, testCase, stubConfigPath));
      const baseUrl = await server.ready;

      const responses = [];
      for (const step of testCase.steps) {
        const response = await fetch(`${baseUrl}${step.path}`, {
          method: "POST",
          headers: {
            authorization: `Bearer ${TOKEN}`,
            "content-type": "application/json",
          },
          body: JSON.stringify(substituteDeep(step.body ?? {}, root)),
          signal: AbortSignal.timeout(60_000),
        });
        const text = await response.text();
        responses.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          // 键序是契约：Rust 侧比的是这个字符串本身，不是解析后的 JSON 值
          bodyText: normalizeText(text, root),
          body: text ? JSON.parse(text) : null,
        });
      }

      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({ responses, tree: await readTree(root) }, null, 2)}\n`,
        "utf8",
      );
      await shutdown(server);
      console.log(`recorded ${testCase.name}`);    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${selected.length} marketplace-write cases from the Node server to meowcode-rs/fixtures/marketplace-write/node`,
  );
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else {
  console.error("usage: node scripts/rust-marketplace-write-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
