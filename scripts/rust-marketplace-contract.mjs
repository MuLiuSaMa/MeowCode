#!/usr/bin/env node
/**
 * 官方市场 + 社区来源读路由的契约 fixtures（`meowcode-rs/fixtures/marketplace/`）：
 * `GET /marketplace`、`GET /marketplace/detail`、`GET /marketplace/community`、
 * `GET /marketplace/community/detail`。
 *
 *   node scripts/rust-marketplace-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-marketplace-contract.mjs record    用 Node 服务端逐个跑用例，把响应与
 *                                                        每一步发出的 HTTP 请求录到
 *                                                        `node/<name>.json`（先 `pnpm build:agent`）
 *   node scripts/rust-marketplace-contract.mjs record community   只录名字匹配的那几条（调试用）
 *
 * 与其它契约的区别：社区源会发真实 HTTP。这里把 `globalThis.fetch` 桩掉喂固定响应
 * （`meowcode-rs/fixtures/marketplace/fetch-stub.mjs`，经 `node --import` 注入服务端进程），
 * **一个字节都不发到网络上**。Rust 侧对应地用 `net::Transport` 的桩实现。
 *
 * 桩只拦 GitCode 的两个 host，其余请求原样放行；每个被拦下的 URL 追加进日志文件，
 * 于是「这一步发了哪些请求」也能进契约——缓存命中 / 未命中、限流重试全靠它比。
 * 请求集合按 URL 排序后比：Node 的 `mapLimited` 并发 12，发起顺序不确定，集合是确定的。
 *
 * 每个用例一个全新的 Node 进程 + 一份全新的树：社区源的内存缓存与图标缓存是模块级的，
 * 复用进程会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符；`<now>` 是「当前 ISO 时间」的占位符——磁盘缓存的
 * `cachedAt` 必须是新鲜的才能命中，而 fixtures 是死的，所以两边各自替换成写盘那一刻的时间。
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "marketplace");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");
const stubScript = path.join(fixturesDir, "fetch-stub.mjs");

const TOKEN = "marketplace-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const NOW_PLACEHOLDER = "<now>";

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

/** 常规 bundles 树：三个条目 + 一个远程 MCP bundle。 */
const bundles = (items, extra = {}) => ({
  "bundles/skills/demo-skill/SKILL.md": SKILL_MD,
  "bundles/plugins/demo-plugin.ts": "export default () => {};",
  "bundles/mcp/demo-mcp.json": JSON.stringify({
    description: "demo mcp",
    server: { url: "https://mcp.example.com" },
  }),
  "bundles/index.json": index(items),
  ...extra,
});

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
  submittedAt: "2026-10-24T00:00:00.000Z",
};
const PLUGIN_META = {
  id: "demo-plugin",
  type: "plugin",
  name: "社区插件",
  description: "社区插件示例",
  category: "开发工具",
  tags: [],
  version: "2.0.0",
  author: "someone",
};
const MCP_META = {
  id: "demo-mcp",
  type: "mcp",
  name: "社区 MCP",
  description: "社区 MCP 示例",
  category: "开发工具",
  tags: [],
  version: "1.0.0",
  author: "someone",
  server: { url: "https://mcp.example.com" },
  requiresEnv: ["MEOWCODE_DEMO_TOKEN"],
};

/** 常规社区 blob 列表。 */
const communityBlobs = () => [
  { path: "skills/demo-skill/item.json", body: JSON.stringify(SKILL_META) },
  { path: "skills/demo-skill/SKILL.md", body: "---\nname: demo-skill\ndescription: x\n---\n技能正文" },
  { path: "plugins/demo-plugin/item.json", body: JSON.stringify(PLUGIN_META) },
  { path: "plugins/demo-plugin/demo-plugin.ts", body: "export default () => 'community';" },
  { path: "mcp/demo-mcp/item.json", body: JSON.stringify(MCP_META) },
];

/** blob 列表 → 桩规则（树 API + 每条 raw 直链）。`sha` 按下标固定，两边都能算出来。 */
function stubRules(blobs, { treeResponses } = {}) {
  const sha = (index) => `sha-${index}`;
  const tree = {
    tree: blobs.map((blob, index) => ({ type: "blob", path: blob.path, sha: sha(index) })),
  };
  const rules = [
    {
      match: "/git/trees/main",
      responses: treeResponses ?? [{ status: 200, body: JSON.stringify(tree) }],
    },
    ...blobs.map((blob, index) => ({
      match: `/blobs/${sha(index)}/`,
      responses: [
        {
          status: blob.status ?? 200,
          ...(blob.bodyHex ? { bodyHex: blob.bodyHex } : { body: blob.body ?? "" }),
        },
      ],
    })),
  ];
  return { hosts: ["api.gitcode.com", "raw.gitcode.com"], rules };
}

/** `parseItem` 产出的条目形状（键序是契约）——磁盘缓存 fixture 用。 */
function communityItem(id, type, fields = {}) {
  const dir = `${type === "skill" ? "skills" : type === "plugin" ? "plugins" : "mcp"}/${id}`;
  const item = {
    id,
    type,
    name: fields.name ?? id,
    description: fields.description ?? `${id}（社区条目）`,
    category: fields.category ?? "效率提升",
    source: "community",
    tags: fields.tags ?? [],
    version: fields.version ?? "0.0.0",
    entry: type === "skill" ? dir : `${dir}/${id}.ts`,
    entryKind: type === "skill" ? "dir" : "file",
  };
  if (fields.icon) item.icon = fields.icon;
  if (type === "mcp" && fields.requiresEnv) item.requiresEnv = fields.requiresEnv;
  if (fields.author) item.author = fields.author;
  if (fields.homepage) item.homepage = fields.homepage;
  item.channel = "community";
  return item;
}

/** `~/.meowcode/.marketplace/community-cache.json` 的内容。 */
const diskCache = (entries, cachedAt) =>
  JSON.stringify({
    cachedAt,
    items: entries.map((entry) => ({ item: entry.item, blobs: entry.blobs })),
  });

const DISK_CACHE = ".meowcode/.marketplace/community-cache.json";
const HOME_SKILL = ".meowcode/skills";
const HOME_PLUGIN = ".meowcode/plugins";
const HOME_MARKERS = ".meowcode/.marketplace";

/** 磁盘缓存里三条常规条目（blob 路径与 `communityBlobs()` 一致）。 */
const diskEntries = () => [
  {
    item: communityItem("demo-skill", "skill", {
      name: "社区技能",
      description: "社区技能示例",
      category: "效率提升",
      tags: ["社区"],
      version: "1.0.0",
      author: "someone",
    }),
    blobs: [
      { path: "skills/demo-skill/item.json", sha: "sha-0" },
      { path: "skills/demo-skill/SKILL.md", sha: "sha-1" },
    ],
  },
  {
    item: communityItem("demo-plugin", "plugin", {
      name: "社区插件",
      description: "社区插件示例",
      category: "开发工具",
      tags: [],
      version: "2.0.0",
      author: "someone",
    }),
    blobs: [
      { path: "plugins/demo-plugin/item.json", sha: "sha-2" },
      { path: "plugins/demo-plugin/demo-plugin.ts", sha: "sha-3" },
    ],
  },
  {
    item: communityItem("demo-mcp", "mcp", {
      name: "社区 MCP",
      description: "社区 MCP 示例",
      category: "开发工具",
      tags: [],
      version: "1.0.0",
      author: "someone",
      requiresEnv: ["MEOWCODE_DEMO_TOKEN"],
    }),
    blobs: [{ path: "mcp/demo-mcp/item.json", sha: "sha-4" }],
  },
];

const list = () => ({ path: "/marketplace" });
const detail = (id, type) => ({ path: "/marketplace/detail", query: { id, type } });
const community = (refresh) => ({
  path: "/marketplace/community",
  ...(refresh ? { query: { refresh: "1" } } : {}),
});
const communityDetail = (id, type) => ({
  path: "/marketplace/community/detail",
  query: { id, type },
});

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const cases = [
  // ---- GET /marketplace：空与缺 bundles ----
  {
    name: "marketplace.list.empty-bundles",
    bundles: "bundles",
    tree: { "bundles/index.json": index([]) },
    steps: [list()],
  },
  {
    name: "marketplace.list.missing-bundles",
    bundles: "bundles",
    tree: {},
    steps: [list()],
  },
  {
    name: "marketplace.list.unset-bundles",
    tree: {},
    steps: [list()],
  },
  {
    name: "marketplace.list.blank-bundles",
    bundles: "",
    tree: {},
    steps: [list()],
  },
  {
    name: "marketplace.list.missing-index",
    bundles: "bundles",
    tree: {
      "bundles/skills/demo-skill/SKILL.md": SKILL_MD,
      "bundles/plugins/demo-plugin.ts": "export default () => {};",
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.corrupt-index",
    bundles: "bundles",
    tree: { "bundles/index.json": "not json" },
    steps: [list()],
  },
  {
    name: "marketplace.list.index-items-is-not-an-array",
    bundles: "bundles",
    tree: { "bundles/index.json": JSON.stringify({ version: 1, items: { nope: true } }) },
    steps: [list()],
  },

  // ---- GET /marketplace：三种 type 与状态 ----
  {
    name: "marketplace.list.three-types",
    bundles: "bundles",
    tree: bundles([skillItem(), pluginItem({ usage: "## 使用说明" }), mcpItem({ requiresEnv: ["MEOWCODE_DEMO_TOKEN"] })]),
    steps: [list()],
  },
  {
    name: "marketplace.list.installed-and-env-ready",
    bundles: "bundles",
    env: { MEOWCODE_DEMO_TOKEN: "x" },
    tree: bundles([skillItem(), pluginItem(), mcpItem({ requiresEnv: ["MEOWCODE_DEMO_TOKEN"] })], {
      [`${HOME_SKILL}/demo-skill/SKILL.md`]: "installed",
      [`${HOME_PLUGIN}/demo-plugin.ts`]: "installed",
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { "demo-mcp": { url: "https://mcp.example.com" } } }),
    }),
    steps: [list()],
  },
  {
    name: "marketplace.list.oauth-capable-false",
    bundles: "bundles",
    tree: {
      "bundles/mcp/demo-mcp.json": JSON.stringify({ server: { command: "npx", args: ["-y", "x"] } }),
      "bundles/index.json": index([mcpItem()]),
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { "demo-mcp": { command: "npx" } } }),
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.oauth-capable-skipped-when-not-installed",
    bundles: "bundles",
    tree: {
      "bundles/mcp/demo-mcp.json": JSON.stringify({ server: { url: "https://mcp.example.com" } }),
      "bundles/index.json": index([mcpItem()]),
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.mcp-without-requires-env",
    bundles: "bundles",
    tree: {
      "bundles/mcp/demo-mcp.json": JSON.stringify({ server: { url: "https://x" } }),
      "bundles/index.json": index([mcpItem()]),
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.empty-requires-env-is-ready",
    bundles: "bundles",
    tree: {
      "bundles/mcp/demo-mcp.json": JSON.stringify({ server: { url: "https://x" } }),
      "bundles/index.json": index([mcpItem({ requiresEnv: [] })]),
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.icons",
    bundles: "bundles",
    tree: bundles([skillItem({ icon: "icons/demo-skill.svg" }), pluginItem({ icon: "icons/demo-plugin.PNG" }), mcpItem({ icon: "icons/missing.svg" })], {
      "bundles/icons/demo-skill.svg": '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>',
    }),
    binaries: {
      "bundles/icons/demo-plugin.PNG": "89504e470d0a1a0a",
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.icon-with-traversal-is-dropped",
    bundles: "bundles",
    tree: {
      "bundles/index.json": index([skillItem({ icon: "icons/../icons/demo-skill.svg" })]),
      "bundles/icons/demo-skill.svg": "<svg/>",
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.icon-unknown-extension",
    bundles: "bundles",
    tree: {
      "bundles/index.json": index([skillItem({ icon: "icons/demo-skill" })]),
      "bundles/icons/demo-skill": "raw bytes",
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.invalid-id",
    bundles: "bundles",
    tree: {
      "bundles/index.json": index([skillItem({ id: "Bad ID", icon: "icons/demo-skill.svg" })]),
      "bundles/icons/demo-skill.svg": "<svg/>",
    },
    steps: [list()],
  },
  {
    name: "marketplace.list.invalid-id-without-an-icon",
    bundles: "bundles",
    tree: {
      "bundles/index.json": index([skillItem({ id: "Bad ID" })]),
    },
    steps: [list()],
  },

  // ---- GET /marketplace/detail ----
  {
    name: "marketplace.detail.skill",
    bundles: "bundles",
    tree: bundles([skillItem(), pluginItem(), mcpItem()]),
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.skill-crlf",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      "bundles/skills/demo-skill/SKILL.md":
        "---\r\nname: demo-skill\r\ndescription: d\r\n---\r\n\r\n正文\r\n\r\n第二段\r\n",
    }),
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.skill-no-frontmatter",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      "bundles/skills/demo-skill/SKILL.md": "  没有 frontmatter 的正文  \n",
    }),
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.skill-unterminated-frontmatter",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      "bundles/skills/demo-skill/SKILL.md": "---\nname: demo-skill\n正文",
    }),
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.skill-double-fence",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      "bundles/skills/demo-skill/SKILL.md": "---\n---\n正文",
    }),
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.skill-missing-file",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      "bundles/skills/demo-skill/SKILL.md": null,
    }),
    dirs: ["bundles/skills/demo-skill"],
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.skill-truncated",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      "bundles/skills/demo-skill/SKILL.md": `---\nname: x\n---\n${"x".repeat(60_001)}`,
    }),
    steps: [detail("demo-skill", "skill")],
  },
  {
    name: "marketplace.detail.plugin-usage",
    bundles: "bundles",
    tree: bundles([pluginItem({ usage: "## 使用说明\n\n正文" })]),
    steps: [detail("demo-plugin", "plugin")],
  },
  {
    name: "marketplace.detail.plugin-without-usage",
    bundles: "bundles",
    tree: bundles([pluginItem()]),
    steps: [detail("demo-plugin", "plugin")],
  },
  {
    name: "marketplace.detail.plugin-blank-usage",
    bundles: "bundles",
    tree: bundles([pluginItem({ usage: "" })]),
    steps: [detail("demo-plugin", "plugin")],
  },
  {
    name: "marketplace.detail.mcp",
    bundles: "bundles",
    tree: bundles([mcpItem({ requiresEnv: ["A"] })]),
    steps: [detail("demo-mcp", "mcp")],
  },
  {
    name: "marketplace.detail.not-found",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("ghost", "skill")],
  },
  {
    name: "marketplace.detail.type-mismatch",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("demo-skill", "plugin")],
  },
  {
    name: "marketplace.detail.missing-type",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [{ path: "/marketplace/detail", query: { id: "demo-skill" } }],
  },
  {
    name: "marketplace.detail.blank-id",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("   ", "skill")],
  },
  {
    name: "marketplace.detail.missing-id",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [{ path: "/marketplace/detail", query: { type: "skill" } }],
  },
  {
    name: "marketplace.detail.invalid-type",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("demo-skill", "team")],
  },
  {
    name: "marketplace.detail.padded-type-is-not-a-type",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("demo-skill", " skill ")],
  },
  {
    name: "marketplace.detail.invalid-id",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("../evil", "skill")],
  },
  {
    name: "marketplace.detail.id-is-trimmed",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("  demo-skill  ", "skill")],
  },

  // ---- GET /marketplace/detail：两级兜底 ----
  {
    name: "marketplace.detail.local-skill-fallback",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      [`${HOME_SKILL}/my-skill/SKILL.md`]:
        "---\nname: 我的技能\ndescription: 本地描述\n---\n本地正文\n",
    }),
    steps: [detail("my-skill", "skill")],
  },
  {
    name: "marketplace.detail.local-skill-without-frontmatter",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      [`${HOME_SKILL}/plain/SKILL.md`]: "  只有正文  ",
    }),
    steps: [detail("plain", "skill")],
  },
  {
    name: "marketplace.detail.local-skill-blank-name",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      [`${HOME_SKILL}/blank/SKILL.md`]: "---\nname:\ndescription: d\n---\n正文",
    }),
    steps: [detail("blank", "skill")],
  },
  {
    name: "marketplace.detail.local-skill-truncated",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      [`${HOME_SKILL}/long/SKILL.md`]: `---\nname: long\n---\n${"y".repeat(60_001)}`,
    }),
    steps: [detail("long", "skill")],
  },
  {
    name: "marketplace.detail.local-skill-not-applied-to-plugins",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      [`${HOME_SKILL}/my-skill/SKILL.md`]: "---\nname: x\n---\n正文",
    }),
    steps: [detail("my-skill", "plugin")],
  },
  {
    name: "marketplace.detail.builtin-fallback",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("computer-control", "plugin")],
  },
  {
    name: "marketplace.detail.builtin-fallback-for-skill",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("claude-code-hooks", "skill")],
  },
  {
    name: "marketplace.detail.builtin-fallback-for-mcp",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("extension-authoring", "mcp")],
  },
  {
    name: "marketplace.detail.builtin-fallback-unknown",
    bundles: "bundles",
    tree: bundles([skillItem()]),
    steps: [detail("nope", "plugin")],
  },
  {
    name: "marketplace.detail.local-wins-over-builtin",
    bundles: "bundles",
    tree: bundles([skillItem()], {
      [`${HOME_SKILL}/computer-control/SKILL.md`]:
        "---\nname: 本地电脑控制\ndescription: 本地\n---\n本地正文",
    }),
    steps: [detail("computer-control", "skill")],
  },
  {
    name: "marketplace.detail.builtin-fallback-when-bundles-missing",
    bundles: "bundles",
    tree: {},
    steps: [detail("computer-control", "plugin")],
  },

  // ---- GET /marketplace/community ----
  {
    name: "community.list.basic",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },
  {
    name: "community.list.official-ids-dedup",
    bundles: "bundles",
    tree: bundles([skillItem(), mcpItem()]),
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },
  {
    name: "community.list.official-ids-all-filtered",
    bundles: "bundles",
    tree: bundles([skillItem(), pluginItem(), mcpItem()]),
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },
  {
    name: "community.list.cache-hit",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [community(), community()],
  },
  {
    name: "community.list.refresh",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [community(), community(true)],
  },
  {
    name: "community.list.refresh-without-the-flag",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [community(), { path: "/marketplace/community", query: { refresh: "true" } }],
  },
  {
    name: "community.list.disk-cache-hit",
    tree: { [DISK_CACHE]: diskCache(diskEntries(), NOW_PLACEHOLDER) },
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },
  {
    name: "community.list.stale-disk-fallback",
    tree: { [DISK_CACHE]: diskCache(diskEntries(), "2020-01-01T00:00:00.000Z") },
    stub: stubRules(communityBlobs(), { treeResponses: [{ status: 404 }] }),
    steps: [community()],
  },
  {
    name: "community.list.corrupt-disk-cache-is-ignored",
    tree: { [DISK_CACHE]: "not json" },
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },
  {
    name: "community.list.rate-limit-retry",
    tree: {},
    stub: stubRules(communityBlobs(), {
      treeResponses: [{ status: 429 }, { status: 200, body: JSON.stringify({ tree: communityBlobs().map((blob, index) => ({ type: "blob", path: blob.path, sha: `sha-${index}` })) }) }],
    }),
    steps: [community()],
  },
  {
    name: "community.list.upstream-failure",
    tree: {},
    stub: stubRules(communityBlobs(), { treeResponses: [{ status: 404 }] }),
    steps: [community()],
  },
  {
    name: "community.list.broken-items-skipped",
    tree: {},
    stub: stubRules([
      { path: "skills/broken-skill/item.json", body: JSON.stringify({ id: "broken-skill", type: "skill", name: "x" }) },
      { path: "skills/type-mismatch/item.json", body: JSON.stringify({ id: "type-mismatch", type: "mcp", name: "x", server: { url: "https://x" } }) },
      { path: "skills/Bad ID/item.json", body: JSON.stringify({ id: "Bad ID", type: "skill", name: "x" }) },
      { path: "skills/Bad ID/SKILL.md", body: "x" },
      { path: "plugins/no-source/item.json", body: JSON.stringify({ id: "no-source", type: "plugin", name: "x" }) },
      { path: "mcp/no-server/item.json", body: JSON.stringify({ id: "no-server", type: "mcp", name: "x" }) },
      { path: "nested/deep/item.json", body: JSON.stringify({ id: "deep", type: "skill", name: "x" }) },
      { path: "README.md", body: "not an item" },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.item-json-unparseable",
    tree: {},
    stub: stubRules([
      { path: "skills/broken/item.json", body: "{ not json" },
      { path: "skills/broken/SKILL.md", body: "x" },
      { path: "skills/ok/item.json", body: JSON.stringify({ id: "ok", type: "skill", name: "好的" }) },
      { path: "skills/ok/SKILL.md", body: "正文" },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.item-json-missing",
    tree: {},
    stub: stubRules([
      { path: "skills/gone/item.json", status: 404 },
      { path: "skills/gone/SKILL.md", body: "x" },
      { path: "skills/ok/item.json", body: JSON.stringify({ id: "ok", type: "skill", name: "好的" }) },
      { path: "skills/ok/SKILL.md", body: "正文" },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.defaults-and-normalization",
    tree: {},
    stub: stubRules([
      { path: "skills/fields/item.json", body: JSON.stringify({ id: "fields", type: "skill", name: "  名字  ", description: "  多行\n描述\t带制表  ", tags: ["a", 1, "b", "c", "d", "e"], version: "  ", icon: "assets/icon.svg", author: "  ", homepage: " https://example.com " }) },
      { path: "skills/fields/SKILL.md", body: "正文" },
      { path: "skills/fields/icon.svg", body: "<svg/>" },
      { path: "skills/fields/assets/icon.svg", body: "<svg/>" },
      { path: "skills/bare/item.json", body: JSON.stringify({ id: "bare", type: "skill" }) },
      { path: "skills/bare/SKILL.md", body: "正文" },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.long-description-is-capped",
    tree: {},
    stub: stubRules([
      { path: "skills/long/item.json", body: JSON.stringify({ id: "long", type: "skill", description: "z".repeat(400) }) },
      { path: "skills/long/SKILL.md", body: "正文" },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.icons",
    tree: {},
    stub: stubRules([
      { path: "skills/demo-skill/item.json", body: JSON.stringify({ ...SKILL_META, icon: "icon.svg" }) },
      { path: "skills/demo-skill/SKILL.md", body: "正文" },
      { path: "skills/demo-skill/icon.svg", body: '<svg xmlns="http://www.w3.org/2000/svg"/>' },
      { path: "plugins/demo-plugin/item.json", body: JSON.stringify({ ...PLUGIN_META, icon: "logo.PNG" }) },
      { path: "plugins/demo-plugin/demo-plugin.ts", body: "x" },
      { path: "plugins/demo-plugin/logo.PNG", bodyHex: "89504e470d0a1a0a" },
      { path: "mcp/demo-mcp/item.json", body: JSON.stringify({ ...MCP_META, icon: "missing.gif" }) },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.icon-fetch-fails",
    tree: {},
    stub: stubRules([
      { path: "skills/demo-skill/item.json", body: JSON.stringify({ ...SKILL_META, icon: "icon.svg" }) },
      { path: "skills/demo-skill/SKILL.md", body: "正文" },
      { path: "skills/demo-skill/icon.svg", status: 404 },
    ]),
    steps: [community()],
  },
  {
    name: "community.list.installed-and-update-available",
    tree: {
      [`${HOME_SKILL}/demo-skill/SKILL.md`]: "installed",
      [`${HOME_MARKERS}/skill-demo-skill.json`]: JSON.stringify({ id: "demo-skill", type: "skill", source: "community", version: "0.9.0" }),
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { "demo-mcp": { url: "https://mcp.example.com" } } }),
      [`${HOME_MARKERS}/mcp-demo-mcp.json`]: JSON.stringify({ id: "demo-mcp", type: "mcp", source: "community", version: "1.0.0" }),
    },
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },
  {
    name: "community.list.env-ready",
    tree: {},
    env: { MEOWCODE_DEMO_TOKEN: "x" },
    stub: stubRules(communityBlobs()),
    steps: [community()],
  },

  // ---- GET /marketplace/community/detail ----
  {
    name: "community.detail.skill",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("demo-skill", "skill")],
  },
  {
    name: "community.detail.plugin",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("demo-plugin", "plugin")],
  },
  {
    name: "community.detail.mcp",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("demo-mcp", "mcp")],
  },
  {
    name: "community.detail.not-found",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("ghost", "skill")],
  },
  {
    name: "community.detail.type-mismatch",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("demo-skill", "plugin")],
  },
  {
    name: "community.detail.invalid-request",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [{ path: "/marketplace/community/detail", query: { id: "demo-skill" } }],
  },
  {
    name: "community.detail.blank-id",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("  ", "skill")],
  },
  {
    name: "community.detail.invalid-id",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [communityDetail("../evil", "skill")],
  },
  {
    name: "community.detail.skill-fetch-fails",
    tree: {},
    stub: stubRules([
      { path: "skills/demo-skill/item.json", body: JSON.stringify(SKILL_META) },
      { path: "skills/demo-skill/SKILL.md", status: 404 },
    ]),
    steps: [communityDetail("demo-skill", "skill")],
  },
  {
    name: "community.detail.uses-the-memory-cache",
    tree: {},
    stub: stubRules(communityBlobs()),
    steps: [community(), communityDetail("demo-skill", "skill")],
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
        cases: cases.map((testCase) => ({
          name: testCase.name,
          ...(testCase.bundles === undefined ? {} : { bundles: testCase.bundles }),
          ...(testCase.env ? { env: testCase.env } : {}),
          ...(testCase.dirs ? { dirs: testCase.dirs } : {}),
          ...(testCase.tree
            ? {
                tree: Object.fromEntries(
                  Object.entries(testCase.tree)
                    .filter(([, content]) => content !== null)
                    .map(([key, content]) => [key, content]),
                ),
              }
            : {}),
          ...(testCase.binaries ? { binaries: testCase.binaries } : {}),
          ...(testCase.stub ? { stub: testCase.stub } : {}),
          steps: testCase.steps,
        })),
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} marketplace cases to meowcode-rs/fixtures/marketplace/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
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
    MEOWCODE_MARKETPLACE_STUB: stubConfigPath,
    ...(testCase.env ?? {}),
  };
  // bundles 缺省 = 完全不注入这个变量（桌面端总是注入，所以两种都要覆盖）
  if (testCase.bundles !== undefined) {
    base.MEOWCODE_MARKETPLACE_DIR = testCase.bundles
      ? path.join(root, testCase.bundles)
      : "";
  }
  return base;
}

function startNodeServer(env) {
  const child = fork(serverScript, [], {
    cwd: repoRoot,
    env,
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    serialization: "advanced",
    // 桩必须先于服务端模块加载：社区源里的 `fetch` 是全局引用，调用时才解析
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

const substitute = (text, root) =>
  text.split(ROOT_PLACEHOLDER).join(root).split(NOW_PLACEHOLDER).join(new Date().toISOString());

async function materialize(root, testCase) {
  for (const relative of testCase.dirs ?? []) {
    await mkdir(path.join(root, relative), { recursive: true });
  }
  for (const [relative, content] of Object.entries(testCase.tree ?? {})) {
    if (content === null) continue; // 显式「不写这个文件」
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, substitute(content, root), "utf8");
  }
  for (const [relative, hex] of Object.entries(testCase.binaries ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, Buffer.from(hex, "hex"));
  }
}

/** 响应里不该出现临时目录（社区树里也没有绝对路径，出现就是漏了占位符）。 */
function assertNoRootLeak(text, root, name) {
  if (text.includes(root) || text.includes(root.replace(/\\/g, "\\\\"))) {
    throw new Error(`${name}: the response leaks the temporary root, add a placeholder`);
  }
}

async function readLog(file) {
  try {
    return (await readFile(file, "utf8")).split("\n").filter(Boolean);
  } catch {
    return [];
  }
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
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-marketplace-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase);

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
        const before = (await readLog(logFile)).length;
        const query = step.query
          ? `?${new URLSearchParams(
              Object.fromEntries(
                Object.entries(step.query).map(([key, value]) => [
                  key,
                  substitute(String(value), root),
                ]),
              ),
            ).toString()}`
          : "";
        const response = await fetch(`${baseUrl}${step.path}${query}`, {
          headers: { authorization: `Bearer ${TOKEN}` },
          signal: AbortSignal.timeout(60_000),
        });
        const text = await response.text();
        assertNoRootLeak(text, root, testCase.name);
        const after = await readLog(logFile);
        responses.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          // 键序是契约：Rust 侧比的是这个字符串本身，不是解析后的 JSON 值
          bodyText: text,
          body: text ? JSON.parse(text) : null,
          requests: after.slice(before).sort(),
        });
      }

      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({ responses }, null, 2)}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      console.log(`recorded ${testCase.name}`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(
    `recorded ${selected.length} marketplace cases from the Node server to meowcode-rs/fixtures/marketplace/node`,
  );
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else {
  console.error("usage: node scripts/rust-marketplace-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
