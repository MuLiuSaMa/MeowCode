#!/usr/bin/env node
/**
 * 第三方市场读路由的契约 fixtures（`meowcode-rs/fixtures/thirdparty/`）。
 *
 *   node scripts/rust-thirdparty-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-thirdparty-contract.mjs record    用 Node 服务端逐个跑用例，把响应录到
 *                                                       `node/<name>.json`（先 `pnpm build:agent`）
 *   node scripts/rust-thirdparty-contract.mjs record thirdparty.detail   只录名字匹配的那几条
 *
 * 两条只读路由：
 *   GET /marketplace/thirdparty?query=&source=&refresh=&cursors=  → { items, sources, icons, nextCursors }
 *   GET /marketplace/thirdparty/detail?id=                        → { item, detail? }
 *
 * **不发真实网络请求**：这两条路由会请求 `https://clawhub.ai` 与 `https://api.skillhub.cn`，
 * 录制时用 `node --import meowcode-rs/fixtures/thirdparty/stub-fetch.mjs` 把 `globalThis.fetch`
 * 换成桩（见 `stub-fetch.mjs` 的路由匹配规则），喂固定响应。
 *
 * 每个用例一个全新的 Node 进程 + 一份全新的 home：列表缓存 / 图标缓存 / ClawHub 的 owner
 * 记忆都是模块级的，跨用例复用会让顺序影响结果。多个请求的用例（缓存命中、refresh）在同一个
 * 进程里连发。
 *
 * 录制内容除了 HTTP 响应，还包含 **fetch 日志**（Node 实际发出的 URL 序列）：重试次数、游标
 * 参数、409 owner 重试、图标下载都在里面，Rust 侧的桩传输必须产出完全相同的序列。
 *
 * `<root>` 是用例专属临时目录的占位符；录制前对响应与日志做 `substituteDeep`（必须在
 * `JSON.stringify` 之前做，否则 Windows 反斜杠会把 JSON 弄坏）。
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "thirdparty");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");
const stubModule = path.join(fixturesDir, "stub-fetch.mjs");

const TOKEN = "thirdparty-contract-token";
const ROOT_PLACEHOLDER = "<root>";

const CLAWHUB = "clawhub.ai";
const SKILLHUB = "api.skillhub.cn";
const LIST_PATH = "/marketplace/thirdparty";
const DETAIL_PATH = "/marketplace/thirdparty/detail";

/** 8 字节 PNG 头：base64 之后不留余数。 */
const PNG_HEAD = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
const BETA_ICON = `${SKILLHUB}/icons/beta.png`;

const ALPHA_MD = "---\nname: alpha\ndescription: x\n---\n# Alpha body";
const BETA_MD = "---\nname: beta\ndescription: y\n---\n# Beta body";

// ---------------------------------------------------------------------------
// 桩路由的小工具
// ---------------------------------------------------------------------------

const ok = (json, extra = {}) => ({ status: 200, json, ...extra });

/** ClawHub 列表：`/api/v1/skills?limit=50&sort=downloads[&cursor=…]` */
function clawhubList(responses, { cursor } = {}) {
  return {
    host: CLAWHUB,
    path: "/api/v1/skills",
    params: { limit: "50", sort: "downloads", ...(cursor ? { cursor } : {}) },
    responses,
  };
}

/** ClawHub 搜索：`/api/v1/search?q=…` */
function clawhubSearch(responses) {
  return { host: CLAWHUB, path: "/api/v1/search", responses };
}

/** SkillHub 列表：`/api/skills?page=…&pageSize=50[&keyword=…]` */
function skillhubList(responses, { page = "1", keyword } = {}) {
  return {
    host: SKILLHUB,
    path: "/api/skills",
    params: { page, pageSize: "50", ...(keyword ? { keyword } : {}) },
    responses,
  };
}

function skillhubIcon(responses) {
  return { host: SKILLHUB, path: "/icons/beta.png", responses };
}

const clawhubItem = (overrides = {}) => ({
  slug: "alpha",
  displayName: "Alpha",
  summary: "Alpha skill summary",
  topics: ["dev", "tools"],
  stats: { downloads: 100 },
  updatedAt: 1_700_000_000,
  latestVersion: { version: "1.0.0" },
  ...overrides,
});

const skillhubSkill = (overrides = {}) => ({
  slug: "beta",
  name: "Beta",
  summary: "Beta skill summary",
  downloads: 200,
  version: "2.0.0",
  updated_at: 1_700_000_100,
  iconUrl: `https://${BETA_ICON}`,
  ...overrides,
});

/** 双源各一页的默认桩（ClawHub 先完成：SkillHub 的响应故意慢 40ms）。 */
function bothSources({ clawhub, skillhub, icon } = {}) {
  return [
    clawhubList(clawhub ?? [ok({ items: [clawhubItem()], nextCursor: "c2" })]),
    skillhubList(
      skillhub ?? [ok({ code: 0, data: { skills: [skillhubSkill()], total: 51 } }, { delayMs: 40 })],
    ),
    skillhubIcon(icon ?? [{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
  ];
}

const clawhubDetailRoute = (responses, params = {}, absent) => ({
  host: CLAWHUB,
  path: "/api/v1/skills/alpha",
  ...(Object.keys(params).length ? { params } : {}),
  ...(absent ? { absent } : {}),
  responses,
});

const clawhubVersionRoute = (responses, params = {}) => ({
  host: CLAWHUB,
  path: "/api/v1/skills/alpha/versions/1.0.0",
  ...(Object.keys(params).length ? { params } : {}),
  responses,
});

const alphaDetail = (skill = {}) => ({
  skill: { slug: "alpha", displayName: "Alpha", summary: "Alpha skill summary", description: ALPHA_MD, stats: { downloads: 100 }, ...skill },
  latestVersion: { version: "1.0.0" },
  owner: { handle: "alice" },
});

const alphaFiles = {
  version: {
    version: "1.0.0",
    files: [
      { path: "SKILL.md", size: Buffer.byteLength(ALPHA_MD), sha256: "0".repeat(64) },
      { path: "refs/a.md", size: 3, sha256: "1".repeat(64) },
    ],
  },
};

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

const cases = [
  // ---- 双源合并 ----
  {
    name: "thirdparty.list.both-sources",
    requests: [{ path: LIST_PATH }],
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.clawhub-only",
    requests: [{ path: LIST_PATH, query: { source: "clawhub" } }],
    // SkillHub 路由留着：一旦被误调，条目里会多出 beta，日志也会多一条
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.skillhub-only",
    requests: [{ path: LIST_PATH, query: { source: "skillhub" } }],
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.invalid-source-is-ignored",
    requests: [{ path: LIST_PATH, query: { source: "evil" } }],
    stub: { routes: bothSources() },
  },

  // ---- 搜索 ----
  {
    name: "thirdparty.list.query-search",
    requests: [{ path: LIST_PATH, query: { query: "alpha" } }],
    stub: {
      routes: [
        clawhubSearch([
          ok({
            results: [
              { slug: "alpha", displayName: "Alpha", summary: "Alpha skill summary", downloads: 100, updatedAt: 1_700_000_000 },
              // 外部注册表聚合结果：必须被过滤掉
              { slug: "external", source: "github", summary: "external", downloads: 999 },
              { slug: "external2", install: { kind: "github" }, summary: "external", downloads: 998 },
            ],
          }),
        ]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill()], total: 1 } }, { delayMs: 40 })], {
          keyword: "alpha",
        }),
        skillhubIcon([{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
      ],
    },
  },
  {
    name: "thirdparty.list.blank-query-is-ignored",
    requests: [{ path: LIST_PATH, query: { query: "   " } }],
    stub: { routes: bothSources() },
  },

  // ---- 游标翻页 ----
  {
    name: "thirdparty.list.clawhub-cursor",
    requests: [{ path: LIST_PATH, query: { cursors: '{"clawhub":"c2"}' } }],
    stub: {
      routes: [
        clawhubList([ok({ items: [clawhubItem({ slug: "alpha-2", displayName: "Alpha 2" })] })]),
        clawhubList([ok({ items: [clawhubItem()], nextCursor: "c3" })], { cursor: "c2" }),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill()], total: 1 } }, { delayMs: 40 })]),
        skillhubIcon([{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
      ],
    },
  },
  {
    name: "thirdparty.list.skillhub-cursor",
    requests: [{ path: LIST_PATH, query: { cursors: '{"skillhub":"2"}' } }],
    stub: {
      routes: [
        clawhubList([ok({ items: [clawhubItem()] })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill()], total: 51 } }, { delayMs: 40 })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill({ slug: "beta-2", name: "Beta 2" })], total: 51 } }, { delayMs: 40 })], {
          page: "2",
        }),
        skillhubIcon([{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
      ],
    },
  },
  {
    name: "thirdparty.list.cursors-invalid-json",
    requests: [{ path: LIST_PATH, query: { cursors: "not-json" } }],
    stub: { routes: [] },
  },
  {
    name: "thirdparty.list.cursors-null",
    requests: [{ path: LIST_PATH, query: { cursors: "null" } }],
    stub: { routes: [] },
  },
  {
    name: "thirdparty.list.cursors-non-object",
    requests: [{ path: LIST_PATH, query: { cursors: '"abc"' } }],
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.cursors-non-string-values",
    requests: [{ path: LIST_PATH, query: { cursors: '{"clawhub":5,"skillhub":"2"}' } }],
    stub: {
      routes: [
        clawhubList([ok({ items: [clawhubItem()], nextCursor: "c2" })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill()], total: 1 } }, { delayMs: 40 })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill({ slug: "beta-2" })], total: 51 } }, { delayMs: 40 })], {
          page: "2",
        }),
        skillhubIcon([{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
      ],
    },
  },

  // ---- 缓存与刷新 ----
  {
    name: "thirdparty.list.cache-hit",
    requests: [{ path: LIST_PATH }, { path: LIST_PATH }],
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.refresh-forces-a-refetch",
    requests: [{ path: LIST_PATH }, { path: LIST_PATH, query: { refresh: "1" } }],
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.refresh-other-values-are-ignored",
    requests: [
      { path: LIST_PATH },
      { path: LIST_PATH, query: { refresh: "0" } },
      { path: LIST_PATH, query: { refresh: "true" } },
    ],
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.cursor-bypasses-the-cache",
    requests: [
      { path: LIST_PATH, query: { source: "skillhub" } },
      { path: LIST_PATH, query: { source: "skillhub", cursors: '{"skillhub":"2"}' } },
    ],
    stub: {
      routes: [
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill()], total: 51 } })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill({ slug: "beta-2" })], total: 51 } })], {
          page: "2",
        }),
        skillhubIcon([{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
      ],
    },
  },

  // ---- 失败与限流 ----
  {
    name: "thirdparty.list.one-source-fails",
    requests: [{ path: LIST_PATH }],
    // 500 会重试 3 次（共 4 次尝试），列表层面降级成 failed
    stub: {
      routes: [clawhubList([ok({ items: [clawhubItem()] })]), skillhubList([{ status: 500, text: "boom" }])],
    },
  },
  {
    name: "thirdparty.list.all-sources-fail",
    requests: [{ path: LIST_PATH }],
    stub: {
      routes: [clawhubList([{ status: 500, text: "boom" }]), skillhubList([{ status: 503, text: "boom" }])],
    },
  },
  {
    name: "thirdparty.list.rate-limit-then-ok",
    requests: [{ path: LIST_PATH }],
    stub: {
      routes: [
        clawhubList([{ status: 429, text: "slow down" }, ok({ items: [clawhubItem()], nextCursor: "c2" })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill()], total: 1 } }, { delayMs: 40 })]),
        skillhubIcon([{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png" } }]),
      ],
    },
  },
  {
    name: "thirdparty.list.skillhub-bad-payload",
    requests: [{ path: LIST_PATH }],
    // 200 + 坏信封：fetchText 成功，不重试；信封校验抛错 → 该源 failed
    stub: {
      routes: [
        clawhubList([ok({ items: [clawhubItem()] })]),
        skillhubList([ok({ code: 1, message: "nope" })]),
      ],
    },
  },
  {
    name: "thirdparty.list.icon-download-fails",
    requests: [{ path: LIST_PATH }],
    stub: { routes: bothSources({ icon: [{ status: 404, text: "nope" }] }) },
  },
  {
    name: "thirdparty.list.icon-without-content-type",
    requests: [{ path: LIST_PATH }],
    stub: {
      routes: bothSources({
        icon: [{ status: 200, base64: PNG_HEAD.toString("base64"), headers: { "content-type": "image/png; charset=binary" } }],
      }),
    },
  },

  // ---- 条目形状与排序 ----
  {
    name: "thirdparty.list.installed-flag",
    requests: [{ path: LIST_PATH }],
    tree: { ".meowcode/skills/clawhub-alpha/SKILL.md": ALPHA_MD },
    stub: { routes: bothSources() },
  },
  {
    name: "thirdparty.list.sort-ties-use-locale-compare",
    requests: [{ path: LIST_PATH, query: { source: "skillhub" } }],
    // 下载量全相同 → 次级键 `name.localeCompare` 决定次序（纯 ASCII：ICU 的 en 与本机默认 locale 一致）
    stub: {
      routes: [
        skillhubList([
          ok({
            code: 0,
            data: {
              skills: [
                skillhubSkill({ slug: "s1", name: "alpha", iconUrl: undefined }),
                skillhubSkill({ slug: "s2", name: "Alpha", iconUrl: undefined }),
                skillhubSkill({ slug: "s3", name: "ALPHA", iconUrl: undefined }),
                skillhubSkill({ slug: "s4", name: "a_b", iconUrl: undefined }),
                skillhubSkill({ slug: "s5", name: "a-b", iconUrl: undefined }),
                skillhubSkill({ slug: "s6", name: "a1", iconUrl: undefined }),
                skillhubSkill({ slug: "s7", name: "a b", iconUrl: undefined }),
              ],
              total: 7,
            },
          }),
        ]),
      ],
    },
  },
  {
    name: "thirdparty.list.filters-and-dedupes",
    requests: [{ path: LIST_PATH, query: { source: "clawhub" } }],
    stub: {
      routes: [
        clawhubList([
          ok({
            items: [
              clawhubItem({ slug: "alpha", summary: `  ${"long ".repeat(80)}end  ` }),
              // 没有 slug：过滤掉
              { displayName: "No slug", summary: "x" },
              // 同 slug 重复：只留第一个
              clawhubItem({ slug: "alpha", displayName: "Alpha duplicate", stats: { downloads: 999 } }),
              clawhubItem({ slug: "beta", displayName: "Beta", summary: "b", stats: { downloads: null }, updatedAt: null }),
              clawhubItem({ slug: "gamma", displayName: "", summary: "", topics: "not-an-array", latestVersion: { version: "" } }),
            ],
            nextCursor: "",
          }),
        ]),
      ],
    },
  },
  {
    name: "thirdparty.list.no-more-pages",
    requests: [{ path: LIST_PATH }],
    stub: {
      routes: [
        clawhubList([ok({ items: [clawhubItem()] })]),
        skillhubList([ok({ code: 0, data: { skills: [skillhubSkill({ iconUrl: undefined })], total: 1 } }, { delayMs: 40 })]),
      ],
    },
  },

  // ---- 详情 ----
  {
    name: "thirdparty.detail.clawhub",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    stub: { routes: [clawhubDetailRoute([ok(alphaDetail())]), clawhubVersionRoute([ok(alphaFiles)])] },
  },
  {
    name: "thirdparty.detail.clawhub-installed",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    tree: { ".meowcode/skills/clawhub-alpha/SKILL.md": ALPHA_MD },
    stub: { routes: [clawhubDetailRoute([ok(alphaDetail())]), clawhubVersionRoute([ok(alphaFiles)])] },
  },
  {
    name: "thirdparty.detail.clawhub-without-description",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    stub: {
      routes: [
        clawhubDetailRoute([ok({ skill: { slug: "alpha", displayName: "Alpha" }, latestVersion: { version: "1.0.0" } })]),
        clawhubVersionRoute([ok(alphaFiles)]),
      ],
    },
  },
  {
    name: "thirdparty.detail.skillhub",
    requests: [{ path: DETAIL_PATH, query: { id: "skillhub-beta" } }],
    stub: {
      routes: [
        { host: SKILLHUB, path: "/api/v1/skills/beta", responses: [ok({ skill: skillhubSkill(), owner: { handle: "bob" }, latestVersion: { version: "2.0.0" } })] },
        {
          host: SKILLHUB,
          path: "/api/v1/skills/beta/files",
          responses: [ok({ count: 2, files: [{ path: "SKILL.md", size: 10, sha256: "0".repeat(64) }, { path: "docs/b.md", size: 3, sha256: "1".repeat(64) }] })],
        },
        {
          host: SKILLHUB,
          path: "/api/v1/skills/beta/file",
          params: { path: "SKILL.md" },
          responses: [{ status: 200, text: BETA_MD }],
        },
      ],
    },
  },
  {
    name: "thirdparty.detail.skillhub-without-skill-md",
    requests: [{ path: DETAIL_PATH, query: { id: "skillhub-beta" } }],
    stub: {
      routes: [
        { host: SKILLHUB, path: "/api/v1/skills/beta", responses: [ok({ skill: skillhubSkill() })] },
        { host: SKILLHUB, path: "/api/v1/skills/beta/files", responses: [ok({ files: [{ path: "docs/b.md", size: 3 }] })] },
      ],
    },
  },
  {
    name: "thirdparty.detail.skillhub-files-fail",
    requests: [{ path: DETAIL_PATH, query: { id: "skillhub-beta" } }],
    // 文件清单失败（重试 4 次）被 try/catch 吞掉 → 没有 detail 键
    stub: {
      routes: [
        { host: SKILLHUB, path: "/api/v1/skills/beta", responses: [ok({ skill: skillhubSkill() })] },
        { host: SKILLHUB, path: "/api/v1/skills/beta/files", responses: [{ status: 500, text: "boom" }] },
      ],
    },
  },
  {
    name: "thirdparty.detail.missing-id",
    requests: [{ path: DETAIL_PATH }],
    stub: { routes: [] },
  },
  {
    name: "thirdparty.detail.blank-id",
    requests: [{ path: DETAIL_PATH, query: { id: "   " } }],
    stub: { routes: [] },
  },
  {
    name: "thirdparty.detail.invalid-id",
    requests: [{ path: DETAIL_PATH, query: { id: "evil-skill" } }],
    stub: { routes: [] },
  },
  {
    name: "thirdparty.detail.invalid-slug",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-..evil" } }],
    stub: { routes: [] },
  },
  {
    name: "thirdparty.detail.not-found",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    stub: { routes: [clawhubDetailRoute([ok({ latestVersion: { version: "1.0.0" } })])] },
  },
  {
    name: "thirdparty.detail.upstream-500",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    // 4 次尝试后抛出最后一次的 `upstream 500: <url>`
    stub: { routes: [clawhubDetailRoute([{ status: 500, text: "boom" }])] },
  },
  {
    name: "thirdparty.detail.transport-failure",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    stub: { routes: [clawhubDetailRoute([{ throw: "boom" }])] },
  },
  {
    name: "thirdparty.detail.ambiguous-owner",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    // 409 → 记住 owner → 带 `?owner=alice` 重试；owner 记忆同样作用于版本端点
    stub: {
      routes: [
        clawhubDetailRoute([ok({ code: "AMBIGUOUS_SKILL_SLUG", matches: [{ ownerHandle: "alice" }] }, { status: 409 })], {}, ["owner"]),
        clawhubDetailRoute([ok(alphaDetail())], { owner: "alice" }),
        clawhubVersionRoute([ok(alphaFiles)], { owner: "alice" }),
      ],
    },
  },
  {
    name: "thirdparty.detail.ambiguous-without-owner",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    stub: {
      routes: [clawhubDetailRoute([ok({ code: "AMBIGUOUS_SKILL_SLUG", matches: [] }, { status: 409 })], {}, ["owner"])],
    },
  },
  {
    name: "thirdparty.detail.ambiguous-retry-fails",
    requests: [{ path: DETAIL_PATH, query: { id: "clawhub-alpha" } }],
    // owner 重试失败（4 次尝试）→ catch 里把**原来的 409 正文**当成详情返回 → not_found
    stub: {
      routes: [
        clawhubDetailRoute([ok({ code: "AMBIGUOUS_SKILL_SLUG", matches: [{ ownerHandle: "alice" }] }, { status: 409 })], {}, ["owner"]),
        clawhubDetailRoute([{ status: 500, text: "boom" }], { owner: "alice" }),
      ],
    },
  },
];

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} thirdparty cases to meowcode-rs/fixtures/thirdparty/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
function buildEnv(root, token, stubPath, logPath) {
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
    MEOWCODE_TP_STUB: stubPath,
    MEOWCODE_TP_LOG: logPath,
  };
}

function startNodeServer(env) {
  const child = fork(serverScript, [], {
    cwd: repoRoot,
    env,
    // 桩必须早于 server.js 求值：`--import` 的模块先跑
    execArgv: ["--import", pathToFileURL(stubModule).href],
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
    const timer = setTimeout(() => reject(new Error(`Agent server not ready in 20s\n${stderr}`)), 20_000);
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

async function materialize(root, testCase) {
  for (const [relative, content] of Object.entries(testCase.tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

/** 把临时目录换成 `<root>`：必须在 `JSON.stringify` 之前做（Windows 反斜杠会破坏 JSON）。 */
function substituteDeep(value, root) {
  if (typeof value === "string") return value.split(root).join(ROOT_PLACEHOLDER);
  if (Array.isArray(value)) return value.map((item) => substituteDeep(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, substituteDeep(item, root)]));
  }
  return value;
}

async function readFetchLog(logPath) {
  try {
    const text = await readFile(logPath, "utf8");
    return text.split("\n").filter(Boolean).map((line) => JSON.parse(line));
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
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-tp-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase);
      const stubPath = path.join(root, "tp-stub.json");
      const logPath = path.join(root, "tp-fetch-log.jsonl");
      await writeFile(stubPath, JSON.stringify(testCase.stub ?? { routes: [] }), "utf8");
      await writeFile(logPath, "", "utf8");

      const server = startNodeServer(buildEnv(root, TOKEN, stubPath, logPath));
      const baseUrl = await server.ready;

      const responses = [];
      for (const request of testCase.requests) {
        const query = request.query
          ? `?${new URLSearchParams(
              Object.fromEntries(
                Object.entries(request.query).map(([key, value]) => [
                  key,
                  String(value).split(ROOT_PLACEHOLDER).join(root),
                ]),
              ),
            ).toString()}`
          : "";
        const response = await fetch(`${baseUrl}${request.path}${query}`, {
          headers: { authorization: `Bearer ${TOKEN}` },
        });
        const text = await response.text();
        responses.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          // 键序是契约：Rust 侧比的是这个字符串本身，不是解析后的 JSON 值
          bodyText: text,
          body: text ? JSON.parse(text) : null,
        });
      }

      const recording = substituteDeep(
        { responses, fetchLog: await readFetchLog(logPath) },
        root,
      );
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(recording, null, 2)}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      console.log(`recorded ${testCase.name} (${recording.fetchLog.length} upstream requests)`);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${selected.length} thirdparty cases from the Node server to meowcode-rs/fixtures/thirdparty/node`);
}

const command = process.argv[2];
const filter = process.argv[3];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record(filter);
} else {
  console.error("usage: node scripts/rust-thirdparty-contract.mjs <write|record> [name-filter]");
  process.exitCode = 1;
}
