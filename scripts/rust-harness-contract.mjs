#!/usr/bin/env node
/**
 * 架构图写路由的契约 fixtures（`meowcode-rs/fixtures/harness/`）：`GET`/`PUT /harness`、
 * `POST /harness/create`、`POST /harness/rename`。
 *
 *   node scripts/rust-harness-contract.mjs export    从 dist/ 导出内置常量（种子图 / 角色注册表 /
 *                                                    档位提示词）到 `builtin/`，Rust 侧 include_str! 读
 *   node scripts/rust-harness-contract.mjs write     重新生成用例表 `cases.json`
 *   node scripts/rust-harness-contract.mjs record    用 Node 服务端逐个跑用例，把每一步的响应与
 *                                                    **请求之后的文件树**录到 `node/<name>.json`
 *                                                    （先 `pnpm build:agent`）
 *
 * 与 `rust-disk-contract.mjs` 的区别：
 * - 三档内置种子图 / 角色中文名 / 档位提示词**不手抄**：Rust 常量由 `export` 从 `dist/` 导出，
 *   手抄 995 行文档逻辑 + 三份大 JSON 必错；
 * - 一个用例可以有多步（PUT 之后 GET 读回、删除之后同名 create）：每一步各录一份文件树。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的树：写用例会改盘，复用会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符，出现在 query / body / session.cwd 里时由两边各自替换。
 * `createdAt` / `updatedAt` 由落盘时刻决定，两次运行必然不同，比对前统一换成 `<ts>`。
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "harness");
const builtinDir = path.join(fixturesDir, "builtin");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "harness-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const TS_PLACEHOLDER = "<ts>";
/** `new Date().toISOString()` 的形状：毫秒固定 3 位、Z 结尾。 */
const ISO_RE = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g;

const WS = `${ROOT_PLACEHOLDER}/workspace`;
const HARNESS = "workspace/.meowcode/harness";
/** 架构图文件：种子之外的用例都用它当工作区里的现成文件。 */
const file = (relative, content) => ({ [relative]: content });
const json = (value) => `${JSON.stringify(value, null, 2)}\n`;

// ---------------------------------------------------------------------------
// 用例里的文档构造
// ---------------------------------------------------------------------------

const node = (id, type, data, position) => ({ id, type, data: { id, ...data }, position });
const agentNode = (name = "主 Agent", extra = {}, position = { x: 40, y: 100 }) =>
  node("main", "agent", { name, ...extra }, position);
const roleNode = (id, extra = {}, position = { x: 400, y: 100 }) =>
  node(id, "role", { name: `名字-${id}`, role: id, ...extra }, position);
const tierNode = (id, extra = {}, position = { x: 400, y: 300 }) =>
  node(id, "tier", { name: `层级-${id}`, ...extra }, position);
const gateNode = (id, extra = {}, position = { x: 760, y: 300 }) =>
  node(id, "gate", { name: `门禁-${id}`, ...extra }, position);
const edge = (id, source, target, type, order) =>
  order === undefined ? { id, source, target, type } : { id, source, target, type, order };

/** 一份结构合法的最小文档：主 Agent + 一个 general 角色（缺其余角色，GET 时会被自动补齐）。 */
const smallDoc = (extra = {}) => ({
  version: 1,
  nodes: [agentNode(), roleNode("general")],
  edges: [edge("main-general", "main", "general", "agent-role")],
  ...extra,
});

// ---------------------------------------------------------------------------
// 用例表
// ---------------------------------------------------------------------------

/** 两侧都要跑的用例表。`tree` 是请求前的磁盘树，`session` 造一个「当前会话」。 */
const cases = [
  // ---- 三档内置种子（seed=1：不读磁盘） ----
  {
    name: "harness.seed.standard",
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard", seed: "1" } }],
  },
  {
    name: "harness.seed.minimal",
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "minimal", seed: "1" } }],
  },
  {
    name: "harness.seed.complex",
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "complex", seed: "1" } }],
  },
  {
    name: "harness.seed.custom-profile-falls-back-to-standard",
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "custom-1", seed: "1" } }],
  },
  {
    name: "harness.seed.ignores-the-file-on-disk",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard", seed: "1" } }],
  },

  // ---- GET /harness（读盘） ----
  {
    name: "harness.get.missing-file-falls-back-to-the-seed",
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.reads-the-file-on-disk",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc({ metadata: { name: "磁盘上的图" } }))),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.completes-missing-roles",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    // 补齐时的 id / 边 id 冲突：图里已经有 planner-2 与 main-planner-2
    name: "harness.get.completion-avoids-id-collisions",
    tree: file(
      `${HARNESS}/standard.json`,
      json({
        version: 1,
        nodes: [
          agentNode(),
          roleNode("general", {}, { x: 400, y: 20 }),
          roleNode("planner-2", { role: "planner" }, { x: 400, y: 140 }),
        ],
        edges: [
          edge("main-general", "main", "general", "agent-role"),
          edge("main-planner-2", "main", "planner-2", "agent-role"),
        ],
      }),
    ),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    // role 节点 x > 520 的不参与 y 的最大值；缺 position 的按 0 算
    name: "harness.get.completion-y-uses-only-the-left-column",
    tree: file(
      `${HARNESS}/standard.json`,
      json({
        version: 1,
        nodes: [
          agentNode(),
          roleNode("general", {}, { x: 400, y: 500 }),
          roleNode("explore", {}, { x: 900, y: 9999 }),
          { id: "planner", type: "role", data: { id: "planner", name: "规划", role: "planner" } },
        ],
        edges: [],
      }),
    ),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.custom-architecture-completes-with-standard-roles",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "custom-1" } }],
  },
  {
    name: "harness.get.minimal-completes-only-its-own-roles",
    tree: file(`${HARNESS}/minimal.json`, json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "minimal" } }],
  },
  {
    name: "harness.get.invalid-file-falls-back-to-the-seed",
    tree: file(`${HARNESS}/standard.json`, JSON.stringify({ version: 1, nodes: "nope", edges: [] })),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.corrupt-file-falls-back-to-the-seed",
    tree: file(`${HARNESS}/standard.json`, "not json at all"),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    // 升级前的单图：标准档在 `.meowcode/harness/<id>.json` 缺失时回落到它
    name: "harness.get.legacy-single-file",
    tree: file("workspace/.meowcode/harness.json", json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    // 自定义架构不回落旧版单图
    name: "harness.get.custom-id-does-not-use-the-legacy-file",
    tree: file("workspace/.meowcode/harness.json", json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "custom-1" } }],
  },
  {
    name: "harness.get.agent-prompt-override",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc({ nodes: [agentNode("主 Agent", { systemPrompt: "  自定义提示词  " })] }))),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.blank-agent-prompt-falls-back-to-the-profile",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc({ nodes: [agentNode("主 Agent", { systemPrompt: "   " })] }))),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.no-agent-node-at-all",
    tree: file(`${HARNESS}/standard.json`, json({ version: 1, nodes: [roleNode("general")], edges: [] })),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.get.invalid-profile",
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "Bad Name" } }],
  },
  {
    name: "harness.get.without-a-session-or-workspace",
    tree: {},
    steps: [{ method: "GET", path: "/harness" }],
  },
  {
    name: "harness.get.uses-the-current-session",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/session-workspace` },
    tree: file("session-workspace/.meowcode/harness/standard.json", json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { profile: "standard" } }],
  },
  {
    // 会话设置里的档位决定缺省 profile 与 agentPrompt 的基准档位
    name: "harness.get.default-profile-comes-from-session-settings",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/session-workspace`,
      entries: [{ type: "session_settings", agentProfile: "complex" }],
    },
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS } }],
  },
  {
    // 自定义架构的 agentPrompt 基准档位同样取当前会话的档位
    name: "harness.get.custom-profile-uses-the-session-tier-for-the-prompt",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/session-workspace`,
      entries: [{ type: "session_settings", agentProfile: "minimal" }],
    },
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc())),
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS, profile: "custom-1" } }],
  },
  {
    // 最后一条 session_settings 说了算；未知值归一化成 standard
    name: "harness.get.unknown-session-tier-normalizes-to-standard",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/session-workspace`,
      entries: [
        { type: "session_settings", agentProfile: "complex" },
        { type: "session_settings", agentProfile: "nonsense" },
      ],
    },
    tree: {},
    steps: [{ method: "GET", path: "/harness", query: { workspace: WS } }],
  },

  // ---- PUT /harness ----
  {
    name: "harness.put.creates-the-file",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { workspace: WS, profile: "standard", document: smallDoc() } }],
  },
  {
    name: "harness.put.overwrites-an-existing-file",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc({ metadata: { name: "旧名字", createdAt: "2020-01-02T03:04:05.006Z" } }))),
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: { workspace: WS, profile: "standard", document: smallDoc({ metadata: { name: "新名字" } }) },
      },
    ],
  },
  {
    // 架构名写进主 Agent 节点名：画布 / 属性面板 / 左栏三处一致
    name: "harness.put.metadata-name-syncs-the-root-agent-name",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "custom-1",
          document: smallDoc({ metadata: { name: "  带空格的名字  " } }),
        },
      },
    ],
  },
  {
    name: "harness.put.blank-metadata-name-is-ignored",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: { workspace: WS, profile: "custom-1", document: smallDoc({ metadata: { name: "   " } }) },
      },
    ],
  },
  {
    // 没有 metadata：updatedAt 追加在文档末尾
    name: "harness.put.adds-metadata-when-absent",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "custom-1",
          document: { version: 1, nodes: [agentNode()], edges: [] },
        },
      },
    ],
  },
  {
    // 键序与数字写法是契约：metadata 在最前、nodes / edges 乱序、整数 / 小数 / 指数 / 负零
    name: "harness.put.key-order-and-number-forms",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "custom-1",
          document: {
            metadata: { description: "metadata 在最前" },
            edges: [
              edge("t-g", "T1", "G4", "tier-gate", 1),
              { id: "g-r", type: "gate-role", target: "implementer", source: "G4" },
            ],
            nodes: [
              {
                position: { y: 1e21, x: -0.5 },
                data: { name: "门禁", id: "G4", onFail: "loop-to:T1" },
                type: "gate",
                id: "G4",
              },
              { id: "T1", type: "tier", data: { id: "T1", name: "层级", instructions: "" }, position: { x: 0, y: -0 } },
              {
                id: "implementer",
                type: "role",
                data: { role: "implementer", name: "实现", tools: ["read_file", "run_command"] },
                position: { x: 400.0, y: 1.5 },
              },
              {
                id: "main",
                type: "agent",
                data: { id: "main", name: "引号\" 反斜杠\\ 换行\n 制表\t 控制\u0001 中文 😀" },
                position: { x: 40, y: 100 },
              },
            ],
            version: 1,
          },
        },
      },
    ],
  },
  {
    name: "harness.put.then-get-reads-it-back",
    tree: {},
    steps: [
      { method: "PUT", path: "/harness", body: { workspace: WS, profile: "custom-2", document: smallDoc() } },
      { method: "GET", path: "/harness", query: { workspace: WS, profile: "custom-2" } },
    ],
  },
  {
    name: "harness.put.creates-the-harness-directory",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: { workspace: `${ROOT_PLACEHOLDER}/fresh`, profile: "standard", document: smallDoc() },
      },
    ],
  },
  {
    name: "harness.put.invalid-missing-fields",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "standard",
          document: {
            version: 2,
            nodes: [
              { type: "agent", data: { name: "没有 id" } },
              { id: "n2", type: "tier" },
              { id: "n3", type: "gate", data: { name: "   " } },
            ],
            edges: [{ source: "n2", target: "n3" }],
          },
        },
      },
    ],
  },
  {
    name: "harness.put.invalid-node-shape",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "standard",
          document: {
            version: 1,
            nodes: [
              { type: "agent", data: { name: "没有 id" } },
              { id: "n2", type: "tier" },
              { id: "n3", type: "gate", data: { name: "   " } },
              { id: "n4", type: "weird", data: { name: "类型不对" } },
              "not-an-object",
              { id: "n5", type: "role", data: { name: "角色", role: 5 } },
            ],
            edges: [{ source: "n2", target: "n3" }, "not-an-object"],
          },
        },
      },
    ],
  },
  {
    name: "harness.put.invalid-references",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "standard",
          document: {
            version: 1,
            nodes: [agentNode(), gateNode("G4", { onFail: "loop-to:nope" })],
            edges: [edge("e1", "main", "ghost", "agent-role")],
          },
        },
      },
    ],
  },
  {
    name: "harness.put.invalid-duplicate-ids",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "standard",
          document: {
            version: 1,
            nodes: [agentNode(), roleNode("general"), roleNode("general")],
            edges: [
              edge("e1", "main", "general", "agent-role"),
              edge("e1", "main", "general", "agent-role"),
            ],
          },
        },
      },
    ],
  },
  {
    name: "harness.put.invalid-role-reference",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "standard",
          document: {
            version: 1,
            nodes: [agentNode(), roleNode("not-a-role"), node("r2", "role", { name: "别名", role: "nope" })],
            edges: [],
          },
        },
      },
    ],
  },
  {
    name: "harness.put.invalid-field-types",
    tree: {},
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: {
          workspace: WS,
          profile: "standard",
          document: {
            version: 1,
            nodes: [
              agentNode(),
              roleNode("general", { tools: ["ok", "  ", 3], systemPrompt: 5 }),
              tierNode("T1", { instructions: 7 }),
              gateNode("G4", { onFail: "loop-to" }),
              gateNode("G5", { onFail: 42 }),
              { id: "pos", type: "tier", data: { id: "pos", name: "坐标" }, position: { x: "1", y: 2 } },
              { id: "pos2", type: "tier", data: { id: "pos2", name: "坐标" }, position: [1, 2] },
              { id: "pos3", type: "tier", data: { id: "pos3", name: "坐标" }, position: null },
            ],
            edges: [edge("e1", "main", "general", "agent-role", "1")],
          },
        },
      },
    ],
  },
  {
    name: "harness.put.invalid-not-an-object",
    tree: {},
    steps: [
      { method: "PUT", path: "/harness", body: { workspace: WS, profile: "standard", document: [1, 2] } },
    ],
  },
  {
    name: "harness.put.invalid-nodes-not-an-array",
    tree: {},
    steps: [
      { method: "PUT", path: "/harness", body: { workspace: WS, profile: "standard", document: { version: 1, nodes: {}, edges: null } } },
    ],
  },
  {
    name: "harness.put.document-missing",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { workspace: WS, profile: "standard" } }],
  },
  {
    name: "harness.put.document-not-an-object",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { workspace: WS, profile: "standard", document: "x" } }],
  },
  {
    name: "harness.put.document-null",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { workspace: WS, profile: "standard", document: null } }],
  },
  {
    name: "harness.put.invalid-profile",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { workspace: WS, profile: "Bad Name", document: smallDoc() } }],
  },
  {
    name: "harness.put.null-profile",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { workspace: WS, profile: null, document: smallDoc() } }],
  },
  {
    name: "harness.put.without-a-session-or-workspace",
    tree: {},
    steps: [{ method: "PUT", path: "/harness", body: { document: smallDoc() } }],
  },
  {
    // 校验不过时不写文件：树必须原封不动
    name: "harness.put.invalid-keeps-the-existing-file",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc())),
    steps: [
      {
        method: "PUT",
        path: "/harness",
        body: { workspace: WS, profile: "standard", document: { version: 1, nodes: [], edges: "x" } },
      },
    ],
  },

  // ---- POST /harness/create ----
  {
    name: "harness.create.default",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS } }],
  },
  {
    name: "harness.create.named-and-cloned-from-minimal",
    tree: {},
    steps: [
      { method: "POST", path: "/harness/create", body: { workspace: WS, name: "我的架构", cloneFrom: "minimal" } },
    ],
  },
  {
    name: "harness.create.cloned-from-complex",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, name: "复杂副本", cloneFrom: "complex" } }],
  },
  {
    name: "harness.create.cloned-from-a-file-on-disk",
    tree: file(`${HARNESS}/custom-9.json`, json(smallDoc())),
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, name: "副本", cloneFrom: "custom-9" } }],
  },
  {
    name: "harness.create.cloned-from-a-missing-custom-architecture",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, cloneFrom: "custom-9" } }],
  },
  {
    name: "harness.create.picks-the-next-free-id",
    tree: {
      [`${HARNESS}/custom-1.json`]: json(smallDoc()),
      [`${HARNESS}/custom-2.json`]: json(smallDoc()),
      [`${HARNESS}/custom-10.json`]: json(smallDoc()),
    },
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS } }],
  },
  {
    name: "harness.create.blank-name-falls-back",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, name: "   " } }],
  },
  {
    name: "harness.create.invalid-clone-from",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, cloneFrom: "Bad Name" } }],
  },
  {
    name: "harness.create.null-clone-from",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, cloneFrom: null } }],
  },
  {
    name: "harness.create.non-string-name",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: WS, name: 5 } }],
  },
  {
    name: "harness.create.without-a-session-or-workspace",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: {} }],
  },
  {
    name: "harness.create.creates-the-harness-directory",
    tree: {},
    steps: [{ method: "POST", path: "/harness/create", body: { workspace: `${ROOT_PLACEHOLDER}/fresh` } }],
  },
  {
    // 删掉之后再建：id 重新从 custom-1 开始
    name: "harness.create.after-delete-reuses-the-id",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc({ metadata: { name: "旧的" } }))),
    steps: [
      { method: "DELETE", path: "/harness/architecture", query: { workspace: WS, id: "custom-1" } },
      { method: "POST", path: "/harness/create", body: { workspace: WS, name: "重建" } },
    ],
  },
  {
    name: "harness.create.then-list",
    tree: {},
    steps: [
      { method: "POST", path: "/harness/create", body: { workspace: WS, name: "列表可见" } },
      { method: "GET", path: "/harness/list", query: { workspace: WS } },
    ],
  },

  // ---- POST /harness/rename ----
  {
    name: "harness.rename.ok",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc({ metadata: { name: "旧名字" } }))),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: "新名字" } }],
  },
  {
    name: "harness.rename.blank-name-falls-back",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc())),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: "   " } }],
  },
  {
    name: "harness.rename.missing-name-falls-back",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc())),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1" } }],
  },
  {
    name: "harness.rename.builtin-is-refused",
    tree: file(`${HARNESS}/standard.json`, json(smallDoc())),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "standard", name: "改名" } }],
  },
  {
    name: "harness.rename.missing-architecture",
    tree: {},
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-9", name: "改名" } }],
  },
  {
    name: "harness.rename.invalid-id",
    tree: {},
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "Bad Name", name: "改名" } }],
  },
  {
    name: "harness.rename.missing-id",
    tree: {},
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, name: "改名" } }],
  },
  {
    name: "harness.rename.non-string-id",
    tree: {},
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: 5, name: "改名" } }],
  },
  {
    name: "harness.rename.non-string-name",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc())),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: 5 } }],
  },
  {
    // 名字不唯一：改成和别的架构一样也放行
    name: "harness.rename.same-name-as-another-architecture",
    tree: {
      [`${HARNESS}/custom-1.json`]: json(smallDoc({ metadata: { name: "同名" } })),
      [`${HARNESS}/custom-2.json`]: json(smallDoc({ metadata: { name: "别的" } })),
    },
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-2", name: "同名" } }],
  },
  {
    // 文件里的文档不合法：rename 读不回来，按「不存在」处理
    name: "harness.rename.invalid-document-is-not-found",
    tree: file(`${HARNESS}/custom-1.json`, JSON.stringify({ version: 1, nodes: "nope", edges: [] })),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: "改名" } }],
  },
  {
    name: "harness.rename.corrupt-file-is-not-found",
    tree: file(`${HARNESS}/custom-1.json`, "not json"),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: "改名" } }],
  },
  {
    name: "harness.rename.without-a-session-or-workspace",
    tree: {},
    steps: [{ method: "POST", path: "/harness/rename", body: { id: "custom-1", name: "改名" } }],
  },
  {
    name: "harness.rename.then-list",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc({ metadata: { name: "旧名字" } }))),
    steps: [
      { method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: "新名字" } },
      { method: "GET", path: "/harness/list", query: { workspace: WS } },
    ],
  },
  {
    // rename 写回的是磁盘上的原文档（不做角色补齐）
    name: "harness.rename.keeps-the-document-as-is",
    tree: file(`${HARNESS}/custom-1.json`, json(smallDoc())),
    steps: [{ method: "POST", path: "/harness/rename", body: { workspace: WS, id: "custom-1", name: "改名" } }],
  },
];

// ---------------------------------------------------------------------------
// export：内置常量从 dist/ 导出，Rust 侧 include_str! 读
// ---------------------------------------------------------------------------

async function exportBuiltin() {
  const load = (name) => import(pathToFileURL(path.join(repoRoot, "dist", "agent", `${name}.js`)).href);
  const harness = await load("harness-document");
  const definition = await load("agent-definition");
  const profiles = await load("agent-profiles");

  await mkdir(builtinDir, { recursive: true });
  const seeds = Object.fromEntries(
    profiles.AGENT_PROFILE_IDS.map((id) => [id, harness.builtinHarnessSeed(id)]),
  );
  await writeFile(path.join(builtinDir, "seeds.json"), `${JSON.stringify(seeds, null, 2)}\n`, "utf8");

  const registry = {
    roles: definition.AGENT_ROLE_NAMES.map((name) => ({
      name,
      label: definition.AGENT_ROLE_LABELS[name],
      description: definition.definitionFor(name).description,
    })),
    profiles: Object.fromEntries(
      profiles.AGENT_PROFILE_IDS.map((id) => [
        id,
        { roles: [...profiles.AGENT_PROFILES[id].roles], prompt: profiles.AGENT_PROFILES[id].prompt },
      ]),
    ),
  };
  await writeFile(path.join(builtinDir, "registry.json"), `${JSON.stringify(registry, null, 2)}\n`, "utf8");
  console.log(`exported ${Object.keys(seeds).length} seeds and ${registry.roles.length} roles to meowcode-rs/fixtures/harness/builtin`);
}

// ---------------------------------------------------------------------------
// write：用例表
// ---------------------------------------------------------------------------

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, tsPlaceholder: TS_PLACEHOLDER, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(`wrote ${cases.length} harness cases to meowcode-rs/fixtures/harness/cases.json`);
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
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
    MEOWCODE_MARKETPLACE_DIR: "",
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

async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree)) {
    const filePath = path.join(root, relative);
    await mkdir(path.dirname(filePath), { recursive: true });
    await writeFile(filePath, content, "utf8");
  }
}

/** 造一个「当前会话」：会话文件（可带 session_settings 条目）+ state.json，Node 启动时会 restore 它。 */
async function materializeSession(root, session) {
  const sessionsDir = path.join(root, "sessions");
  await mkdir(sessionsDir, { recursive: true });
  const cwd = session.cwd.split(ROOT_PLACEHOLDER).join(root);
  const filePath = path.join(sessionsDir, session.file);
  const lines = [
    JSON.stringify({
      type: "session",
      version: 1,
      id: "contract-session",
      cwd,
      createdAt: "2026-01-01T00:00:00.000Z",
    }),
    ...(session.entries ?? []).map((entry) => JSON.stringify(entry)),
  ];
  await writeFile(filePath, `${lines.join("\n")}\n`, "utf8");
  await writeFile(
    path.join(sessionsDir, "state.json"),
    JSON.stringify({ version: 1, lastSessionFile: filePath, updatedAt: "2026-01-01T00:00:00.000Z" }),
    "utf8",
  );
}

/** 只看几层 `.meowcode`：会话目录与 worktrees 不属于磁盘契约。 */
async function readTree(root) {
  const out = {};
  const scopes = [".meowcode", "workspace/.meowcode", "fresh/.meowcode", "session-workspace/.meowcode"];
  for (const scope of scopes) {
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
        if (item.isDirectory()) await walk(full, relative);
        else out[relative] = normalizeText(await readFile(full, "utf8"), root);
      }
    };
    await walk(base, scope);
  }
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
}

/** 时间戳与临时目录每次运行都不同：换成占位符再比。 */
function normalizeText(text, root) {
  return text.split(root).join(ROOT_PLACEHOLDER).replace(ISO_RE, TS_PLACEHOLDER);
}

function normalizeBody(value, root) {
  if (Array.isArray(value)) return value.map((item) => normalizeBody(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, normalizeBody(item, root)]));
  }
  if (typeof value === "string") return normalizeText(value, root);
  return value;
}

const substitute = (text, root) => text.split(ROOT_PLACEHOLDER).join(root);

/** 在对象里替换占位符，替换完再序列化：Windows 路径的反斜杠不能裸着进 JSON 字符串。 */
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

async function record() {
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-harness-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase.tree ?? {});
      if (testCase.session) await materializeSession(root, testCase.session);

      const server = startNodeServer(buildEnv(root, TOKEN));
      const baseUrl = await server.ready;

      const steps = [];
      for (const step of testCase.steps) {
        const query = step.query
          ? `?${new URLSearchParams(
              Object.fromEntries(
                Object.entries(step.query).map(([key, value]) => [key, substitute(String(value), root)]),
              ),
            ).toString()}`
          : "";
        const init = {
          method: step.method,
          headers: { authorization: `Bearer ${TOKEN}` },
        };
        if (step.body !== undefined) {
          init.headers["content-type"] = "application/json";
          init.body = JSON.stringify(substituteDeep(step.body, root));
        }
        const response = await fetch(`${baseUrl}${step.path}${query}`, init);
        const text = await response.text();
        steps.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          body: normalizeBody(text ? JSON.parse(text) : null, root),
          tree: await readTree(root),
        });
      }

      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify({ steps }, null, 2)}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${cases.length} harness cases from the Node server to meowcode-rs/fixtures/harness/node`);
}

const command = process.argv[2];
if (command === "export") {
  await exportBuiltin();
} else if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-harness-contract.mjs <export|write|record>");
  process.exitCode = 1;
}
