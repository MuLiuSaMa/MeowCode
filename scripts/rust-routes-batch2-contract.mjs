#!/usr/bin/env node
/**
 * 第二批路由的契约 fixtures（`meowcode-rs/fixtures/routes-batch2/`）。
 *
 *   node scripts/rust-routes-batch2-contract.mjs record   起真实 Node 服务端逐个跑用例，把状态码、
 *                                                          `content-type` / `cache-control`、响应体原文
 *                                                          与请求前后的文件树写进 `cases.json`
 *   node scripts/rust-routes-batch2-contract.mjs check    重新跑一遍并与 `cases.json` 逐字节比对
 *
 * 覆盖 8 条路由：
 *   GET    /learning/items          学习产物快照（设置页）
 *   POST   /learning/skill          删除 / 重新启用 / 回滚一个学习技能
 *   POST   /learning/clear          清空两层学习根
 *   GET    /session/plan            当前会话的最新计划
 *   GET    /session/checkpoints     当前会话的检查点时间线
 *   GET    /session/changes         当前会话的文件改动聚合（`summary=1` 去掉 diff）
 *   GET    /approval-rules          项目级审批规则
 *   DELETE /approval-rules          删一条 / 清空（`all=1`）
 *
 * 为什么是这 8 条：`docs/plan/rust-migration-remaining.md` 的 A 类清单里其余路由都读
 * `runtime.current` 的进程内状态；这 8 条只依赖磁盘（学习根 / 会话文件 / approvals.json）
 * 与 `state.json` 指向的当前会话，Rust 侧能独立复刻。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的临时树：
 *  - `tree` 是请求前的磁盘树（相对临时根）；`session` 造一个「当前会话」（会话文件 + state.json）；
 *  - `<root>` 是临时根占位符，出现在 query / body / session.cwd 与响应体里时由两边各自替换；
 *  - `journal.jsonl` 里的 `id` / `ts` 每次写都不一样，比对前统一换成 `<id>` / `<ts>`。
 *
 * Node 的响应是 `JSON.stringify(body)` 原文：比的是这个字符串本身，键序是契约。
 */
import { fork } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "routes-batch2");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "routes-batch2-contract-token";
const ROOT_PLACEHOLDER = "<root>";

const PROJECT_LEARNING = "workspace/.meowcode/learning";
const USER_LEARNING = ".meowcode/learning";
const APPROVALS = "workspace/.meowcode/approvals.json";

const PROJECT_PROFILE = JSON.stringify({
  version: 1,
  traits: [
    {
      dimension: "communication",
      statement: "用户偏好先给结论再展开。",
      confidence: 0.8,
      evidence: ["s1: 先给结论"],
      lastConfirmed: "2026-01-02",
      status: "active",
    },
  ],
  updatedAt: "2026-01-02T00:00:00.000Z",
});

const USER_PROFILE = JSON.stringify({
  version: 1,
  traits: [
    {
      dimension: "toolchain",
      statement: "用户常用 Windows + git bash。",
      confidence: 0.95,
      evidence: ["s2: 环境说明"],
      lastConfirmed: "2026-01-03",
      status: "active",
      userStated: true,
    },
  ],
  updatedAt: "2026-01-03T00:00:00.000Z",
});

const PROJECT_GUIDELINES = JSON.stringify({
  version: 1,
  items: [
    {
      id: "aaaa1111",
      text: "改完 Rust 先跑 cargo fmt。",
      trigger: { filePattern: "**/*.rs" },
      status: "active",
      confidence: 0.7,
      created: "2026-01-02T00:00:00.000Z",
    },
  ],
  updatedAt: "2026-01-02T00:00:00.000Z",
});

const USER_GUIDELINES = JSON.stringify({
  version: 1,
  items: [
    {
      id: "bbbb2222",
      text: "提交前先看 git status。",
      trigger: { command: "git commit" },
      status: "tentative",
      confidence: 0.5,
      created: "2026-01-03T00:00:00.000Z",
    },
  ],
  updatedAt: "2026-01-03T00:00:00.000Z",
});

const PROJECT_LEDGER = JSON.stringify({
  version: 1,
  updatedAt: "2026-01-02T00:00:00.000Z",
  perAdaptation: {
    "project:guideline:aaaa1111": {
      helped: 3,
      hurt: 1,
      applied: 5,
      status: "active",
      revision: 2,
      lastOutcomeAt: "2026-01-02T00:00:00.000Z",
    },
  },
  dailyCalls: { date: "2026-01-02", count: 4 },
});

const USER_LEDGER = JSON.stringify({
  version: 1,
  updatedAt: "2026-01-03T00:00:00.000Z",
  perAdaptation: {
    "user:skill:gamma": {
      helped: 2,
      hurt: 0,
      applied: 2,
      status: "active",
      revision: 1,
      lastOutcomeAt: "2026-01-03T00:00:00.000Z",
    },
  },
  dailyCalls: { date: "2026-01-03", count: 9 },
});

function skillFile(meta, body) {
  const lines = ["---"];
  for (const [key, value] of Object.entries(meta)) lines.push(`${key}: ${value}`);
  lines.push("---", "", body.trimEnd(), "");
  return lines.join("\n");
}

const PROJECT_JOURNAL = [
  JSON.stringify({
    id: "11111111",
    ts: "2026-01-02T00:00:00.000Z",
    action: "apply",
    scope: "project",
    kind: "skill",
    name: "alpha",
    revision: 1,
    actor: "model",
    reason: "created",
  }),
  JSON.stringify({
    id: "22222222",
    ts: "2026-01-02T01:00:00.000Z",
    action: "retire",
    scope: "project",
    kind: "skill",
    name: "sleepy",
    revision: 1,
    actor: "model",
    reason: "hurt twice",
  }),
].join("\n") + "\n";

const SESSION_ENTRIES = [
  {
    type: "message",
    id: "m1",
    parentId: "contract-session",
    timestamp: "2026-01-01T00:00:01.000Z",
    message: { role: "user", content: "先看计划" },
  },
  {
    type: "plan",
    id: "p1",
    parentId: "m1",
    timestamp: "2026-01-01T00:00:02.000Z",
    steps: [{ title: "第一步", status: "completed" }],
  },
  {
    type: "message",
    id: "m2",
    parentId: "p1",
    timestamp: "2026-01-01T00:00:03.000Z",
    message: { role: "assistant", content: "好" },
  },
  {
    type: "checkpoint",
    id: "c1",
    parentId: "m2",
    timestamp: "2026-01-01T00:00:04.000Z",
    label: "before-edit",
    auto: false,
    turnId: "t1",
    fileChanges: ["src/a.ts", "src/b.ts"],
  },
  {
    type: "message",
    id: "m3",
    parentId: "c1",
    timestamp: "2026-01-01T00:00:05.000Z",
    message: { role: "user", content: "继续" },
  },
  {
    type: "checkpoint",
    id: "c2",
    parentId: "m3",
    timestamp: "2026-01-01T00:00:06.000Z",
    auto: true,
    fileChanges: [],
    snapshot: { count: 2, bytes: 128 },
  },
  {
    type: "plan",
    id: "p2",
    parentId: "c2",
    timestamp: "2026-01-01T00:00:07.000Z",
    steps: [
      { title: "第一步", status: "completed" },
      { title: "第二步", status: "in_progress" },
    ],
    explanation: "换了实现顺序",
  },
];

/** 文件改动用例：同一路径两条 + 另一条路径，时间戳故意乱序。 */
const CHANGE_ENTRIES = [
  {
    type: "message",
    id: "m1",
    parentId: "contract-session",
    timestamp: "2026-01-01T00:00:01.000Z",
    message: { role: "user", content: "改文件" },
  },
  {
    type: "file_change",
    id: "f1",
    parentId: "m1",
    timestamp: "2026-01-01T00:00:03.000Z",
    path: "src/a.ts",
    operation: "edit_file",
    diff: "@@ -1,2 +1,3 @@\n- removed a\n+ added a\n+ added b\n context",
  },
  {
    type: "file_change",
    id: "f2",
    parentId: "f1",
    timestamp: "2026-01-01T00:00:02.000Z",
    path: "src/b.ts",
    operation: "write_file",
    diff: "@@ -0,0 +1,2 @@\n+line 1\n+line 2",
  },
  {
    type: "file_change",
    id: "f3",
    parentId: "f2",
    timestamp: "2026-01-01T00:00:05.000Z",
    path: "src/a.ts",
    operation: "write_file",
    diff: "@@ -1,1 +1,1 @@\n- gone\n+ kept\n",
  },
];

/** 超过 40k 的 diff：验证聚合后的截断后缀。 */
const LONG_DIFF = `@@ -1,1 +1,1 @@\n-${"x".repeat(20_000)}\n+${"y".repeat(20_500)}`;

const cases = [
  // ------------------------------------------------------------------
  // GET /learning/items
  // ------------------------------------------------------------------
  {
    name: "learning.items.reads-both-scopes",
    method: "GET",
    path: "/learning/items",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${PROJECT_LEARNING}/profile.json`]: PROJECT_PROFILE,
      [`${PROJECT_LEARNING}/guidelines.json`]: PROJECT_GUIDELINES,
      [`${PROJECT_LEARNING}/ledger.json`]: PROJECT_LEDGER,
      [`${PROJECT_LEARNING}/journal.jsonl`]: PROJECT_JOURNAL,
      [`${PROJECT_LEARNING}/skills/alpha/SKILL.md`]: skillFile(
        {
          name: "alpha",
          description: "部署前先跑测试",
          status: "active",
          created: "2026-01-02T00:00:00.000Z",
          revision: "2",
          evidence: "4",
        },
        "# alpha\n\n正文",
      ),
      [`${PROJECT_LEARNING}/skills/beta/SKILL.md`]: skillFile(
        {
          name: "beta",
          description: "beta 技能",
          status: "tentative",
          created: "2026-01-02T01:00:00.000Z",
        },
        "# beta",
      ),
      [`${USER_LEARNING}/profile.json`]: USER_PROFILE,
      [`${USER_LEARNING}/guidelines.json`]: USER_GUIDELINES,
      [`${USER_LEARNING}/ledger.json`]: USER_LEDGER,
      [`${USER_LEARNING}/skills/gamma/SKILL.md`]: skillFile(
        {
          name: "gamma",
          description: "用户级技能",
          status: "active",
          created: "2026-01-03T00:00:00.000Z",
        },
        "# gamma",
      ),
    },
  },
  {
    name: "learning.items.empty-roots",
    method: "GET",
    path: "/learning/items",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "learning.items.without-a-session",
    method: "GET",
    path: "/learning/items",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    tree: {},
  },
  {
    name: "learning.items.disabled",
    method: "GET",
    path: "/learning/items",
    env: { MEOWCODE_SELF_LEARNING: "0" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    // 查询串不参与路由：响应与上一条逐字节相同
    name: "learning.items.with-query",
    method: "GET",
    path: "/learning/items?refresh=1&cwd=x",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "learning.items.post-is-404",
    method: "POST",
    path: "/learning/items",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    tree: {},
  },
  {
    name: "learning.items.trailing-slash-is-404",
    method: "GET",
    path: "/learning/items/",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    tree: {},
  },
  {
    name: "learning.items.missing-token-is-401",
    method: "GET",
    path: "/learning/items",
    env: { MEOWCODE_SELF_LEARNING: "1" },
    anonymous: true,
    tree: {},
  },

  // ------------------------------------------------------------------
  // POST /learning/skill
  // ------------------------------------------------------------------
  {
    name: "learning.skill.delete-project",
    method: "POST",
    path: "/learning/skill",
    body: { action: "delete", scope: "project", name: "alpha" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${PROJECT_LEARNING}/skills/alpha/SKILL.md`]: skillFile(
        { name: "alpha", description: "要删的", status: "active" },
        "# alpha",
      ),
      [`${PROJECT_LEARNING}/skills/beta/SKILL.md`]: skillFile(
        { name: "beta", description: "留下的", status: "active" },
        "# beta",
      ),
    },
  },
  {
    name: "learning.skill.delete-user",
    method: "POST",
    path: "/learning/skill",
    body: { action: "delete", scope: "user", name: "gamma" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${USER_LEARNING}/skills/gamma/SKILL.md`]: skillFile(
        { name: "gamma", description: "用户级", status: "active" },
        "# gamma",
      ),
    },
  },
  {
    name: "learning.skill.reactivate",
    method: "POST",
    path: "/learning/skill",
    body: { action: "reactivate", scope: "project", name: "sleepy" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${PROJECT_LEARNING}/skills/sleepy/SKILL.md`]: skillFile(
        {
          name: "sleepy",
          description: "退役过的",
          status: "retired",
          created: "2026-01-01T00:00:00.000Z",
          revision: "3",
          evidence: "2",
        },
        "# sleepy\n\n正文",
      ),
    },
  },
  {
    name: "learning.skill.rollback",
    method: "POST",
    path: "/learning/skill",
    body: { action: "rollback", scope: "project", name: "build" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${PROJECT_LEARNING}/skills/build/SKILL.md`]: skillFile(
        { name: "build", description: "构建技能 v2", status: "active", revision: "2" },
        "# build\n\nv2",
      ),
      [`${PROJECT_LEARNING}/history/skill/build/1.md`]: skillFile(
        { name: "build", description: "构建技能 v1", status: "active", revision: "1" },
        "# build\n\nv1",
      ),
    },
  },
  {
    name: "learning.skill.rollback-without-history",
    method: "POST",
    path: "/learning/skill",
    body: { action: "rollback", scope: "project", name: "orphan" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${PROJECT_LEARNING}/skills/orphan/SKILL.md`]: skillFile(
        { name: "orphan", description: "没有历史", status: "active", revision: "2" },
        "# orphan",
      ),
    },
  },
  {
    name: "learning.skill.unknown-name",
    method: "POST",
    path: "/learning/skill",
    body: { action: "delete", scope: "project", name: "missing" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "learning.skill.invalid-name",
    method: "POST",
    path: "/learning/skill",
    body: { action: "delete", scope: "project", name: "Bad Name" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "learning.skill.invalid-action",
    method: "POST",
    path: "/learning/skill",
    body: { action: "nuke", scope: "project", name: "alpha" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "learning.skill.invalid-scope",
    method: "POST",
    path: "/learning/skill",
    body: { action: "delete", scope: "global", name: "alpha" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "learning.skill.missing-body",
    method: "POST",
    path: "/learning/skill",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },

  // ------------------------------------------------------------------
  // POST /learning/clear
  // ------------------------------------------------------------------
  {
    name: "learning.clear.clears-both-roots",
    method: "POST",
    path: "/learning/clear",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [`${PROJECT_LEARNING}/profile.json`]: PROJECT_PROFILE,
      [`${PROJECT_LEARNING}/skills/alpha/SKILL.md`]: skillFile(
        { name: "alpha", description: "a", status: "active" },
        "# alpha",
      ),
      [`${USER_LEARNING}/profile.json`]: USER_PROFILE,
      [`${USER_LEARNING}/ledger.json`]: USER_LEDGER,
    },
  },
  {
    name: "learning.clear.empty-roots",
    method: "POST",
    path: "/learning/clear",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },

  // ------------------------------------------------------------------
  // GET /approval-rules
  // ------------------------------------------------------------------
  {
    name: "approval-rules.get",
    method: "GET",
    path: "/approval-rules",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify(
        {
          version: 1,
          rules: [
            {
              id: "r1",
              tool: "run_command",
              match: { kind: "command-prefix", value: "pnpm test" },
              createdAt: "2026-01-02T00:00:00.000Z",
            },
            {
              id: "r2",
              tool: "write_file",
              match: { kind: "path", value: "src/a.ts", fileSha: "sha-1" },
              createdAt: "2026-01-03T00:00:00.000Z",
            },
          ],
        },
        null,
        2,
      )}\n`,
    },
  },
  {
    name: "approval-rules.get.with-workspace-query",
    method: "GET",
    path: "/approval-rules",
    query: { workspace: `${ROOT_PLACEHOLDER}/workspace` },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify({
        version: 1,
        rules: [
          {
            id: "r1",
            tool: "run_command",
            match: { kind: "command-exact", value: "pnpm lint" },
            createdAt: "2026-01-02T00:00:00.000Z",
          },
        ],
      })}\n`,
    },
  },
  {
    name: "approval-rules.get.unknown-workspace-falls-back",
    method: "GET",
    path: "/approval-rules",
    query: { workspace: "Z:/not-a-known-workspace" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify({
        version: 1,
        rules: [
          {
            id: "r9",
            tool: "run_command",
            match: { kind: "tool", value: "" },
            createdAt: "2026-01-02T00:00:00.000Z",
          },
        ],
      })}\n`,
    },
  },
  {
    name: "approval-rules.get.filters-invalid-rules",
    method: "GET",
    path: "/approval-rules",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify({
        version: 1,
        rules: [
          { id: "ok", tool: "read_file", match: { kind: "tool", value: "" }, createdAt: "2026-01-02T00:00:00.000Z" },
          { id: 42, tool: "read_file", match: { kind: "tool", value: "" }, createdAt: "x" },
          { tool: "read_file", match: { kind: "tool", value: "" }, createdAt: "x" },
          { id: "no-match", tool: "read_file", createdAt: "x" },
          null,
          "nope",
        ],
      })}\n`,
    },
  },
  {
    name: "approval-rules.get.bad-json",
    method: "GET",
    path: "/approval-rules",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: { [APPROVALS]: "{not json" },
  },
  {
    name: "approval-rules.get.without-a-session",
    method: "GET",
    path: "/approval-rules",
    tree: {},
  },
  {
    name: "approval-rules.post-is-404",
    method: "POST",
    path: "/approval-rules",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },

  // ------------------------------------------------------------------
  // DELETE /approval-rules
  // ------------------------------------------------------------------
  {
    name: "approval-rules.delete.one",
    method: "DELETE",
    path: "/approval-rules",
    query: { id: "r1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify(
        {
          version: 1,
          rules: [
            { id: "r1", tool: "a", match: { kind: "tool", value: "" }, createdAt: "2026-01-01T00:00:00.000Z" },
            { id: "r2", tool: "b", match: { kind: "tool", value: "" }, createdAt: "2026-01-01T00:00:00.000Z" },
          ],
        },
        null,
        2,
      )}\n`,
    },
  },
  {
    name: "approval-rules.delete.unknown-rule",
    method: "DELETE",
    path: "/approval-rules",
    query: { id: "nope" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify(
        {
          version: 1,
          rules: [
            { id: "r1", tool: "a", match: { kind: "tool", value: "" }, createdAt: "2026-01-01T00:00:00.000Z" },
          ],
        },
        null,
        2,
      )}\n`,
    },
  },
  {
    name: "approval-rules.delete.missing-id",
    method: "DELETE",
    path: "/approval-rules",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify(
        {
          version: 1,
          rules: [
            { id: "r1", tool: "a", match: { kind: "tool", value: "" }, createdAt: "2026-01-01T00:00:00.000Z" },
          ],
        },
        null,
        2,
      )}\n`,
    },
  },
  {
    name: "approval-rules.delete.all",
    method: "DELETE",
    path: "/approval-rules",
    query: { all: "1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {
      [APPROVALS]: `${JSON.stringify(
        {
          version: 1,
          rules: [
            { id: "r1", tool: "a", match: { kind: "tool", value: "" }, createdAt: "2026-01-01T00:00:00.000Z" },
            { id: "r2", tool: "b", match: { kind: "tool", value: "" }, createdAt: "2026-01-01T00:00:00.000Z" },
          ],
        },
        null,
        2,
      )}\n`,
    },
  },
  {
    name: "approval-rules.delete.all-when-empty",
    method: "DELETE",
    path: "/approval-rules",
    query: { all: "1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace` },
    tree: {},
  },
  {
    name: "approval-rules.delete.without-a-session",
    method: "DELETE",
    path: "/approval-rules",
    query: { id: "r1" },
    tree: {},
  },

  // ------------------------------------------------------------------
  // GET /session/plan
  // ------------------------------------------------------------------
  {
    name: "session.plan.latest",
    method: "GET",
    path: "/session/plan",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace`, entries: SESSION_ENTRIES },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "session.plan.without-explanation",
    method: "GET",
    path: "/session/plan",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/workspace`,
      entries: [
        {
          type: "plan",
          id: "p1",
          parentId: "contract-session",
          timestamp: "2026-01-01T00:00:02.000Z",
          steps: [{ title: "唯一一步", status: "pending" }],
        },
      ],
    },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "session.plan.none",
    method: "GET",
    path: "/session/plan",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/workspace`,
      entries: [
        {
          type: "message",
          id: "m1",
          parentId: "contract-session",
          timestamp: "2026-01-01T00:00:01.000Z",
          message: { role: "user", content: "hi" },
        },
      ],
    },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "session.plan.without-a-session",
    method: "GET",
    path: "/session/plan",
    tree: {},
  },
  {
    name: "session.plan.post-is-404",
    method: "POST",
    path: "/session/plan",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace`, entries: SESSION_ENTRIES },
    tree: {},
  },

  // ------------------------------------------------------------------
  // GET /session/checkpoints
  // ------------------------------------------------------------------
  {
    name: "session.checkpoints.timeline",
    method: "GET",
    path: "/session/checkpoints",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace`, entries: SESSION_ENTRIES },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "session.checkpoints.none",
    method: "GET",
    path: "/session/checkpoints",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/workspace`,
      entries: [
        {
          type: "message",
          id: "m1",
          parentId: "contract-session",
          timestamp: "2026-01-01T00:00:01.000Z",
          message: { role: "user", content: "hi" },
        },
      ],
    },
    tree: {},
  },
  {
    name: "session.checkpoints.without-a-session",
    method: "GET",
    path: "/session/checkpoints",
    tree: {},
  },

  // ------------------------------------------------------------------
  // GET /session/changes
  // ------------------------------------------------------------------
  {
    name: "session.changes.aggregate",
    method: "GET",
    path: "/session/changes",
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace`, entries: CHANGE_ENTRIES },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "session.changes.summary",
    method: "GET",
    path: "/session/changes",
    query: { summary: "1" },
    session: { file: "s1.jsonl", cwd: `${ROOT_PLACEHOLDER}/workspace`, entries: CHANGE_ENTRIES },
    tree: { "workspace/keep.txt": "x" },
  },
  {
    name: "session.changes.truncates-long-diff",
    method: "GET",
    path: "/session/changes",
    session: {
      file: "s1.jsonl",
      cwd: `${ROOT_PLACEHOLDER}/workspace`,
      entries: [
        {
          type: "file_change",
          id: "f1",
          parentId: "contract-session",
          timestamp: "2026-01-01T00:00:01.000Z",
          path: "src/long.ts",
          operation: "edit_file",
          diff: LONG_DIFF,
        },
      ],
    },
    tree: {},
  },
  {
    name: "session.changes.without-a-session",
    method: "GET",
    path: "/session/changes",
    tree: {},
  },
];

// ---- 共用 ----

function buildEnv(root, token, extra = {}) {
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
    ...extra,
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
  return { child, ready, exited, stderr: () => stderr };
}

async function materializeTree(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

async function materializeSession(root, session) {
  const sessionsDir = path.join(root, "sessions");
  await mkdir(sessionsDir, { recursive: true });
  const cwd = session.cwd.split(ROOT_PLACEHOLDER).join(root);
  const file = path.join(sessionsDir, session.file);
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
  await writeFile(file, `${lines.join("\n")}\n`, "utf8");
  await writeFile(
    path.join(sessionsDir, "state.json"),
    JSON.stringify({ version: 1, lastSessionFile: file, updatedAt: "2026-01-01T00:00:00.000Z" }),
    "utf8",
  );
}

/** 只看学习产物与审批规则：Node 启动时可能写别的文件，不属于这 8 条路由的契约。 */
const TREE_ROOTS = [
  ".meowcode/learning",
  "workspace/.meowcode/learning",
  ".meowcode/approvals.json",
  "workspace/.meowcode/approvals.json",
];

async function readTree(root) {
  const out = {};
  const walk = async (dir, prefix) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const relative = `${prefix}/${entry.name}`;
      const absolute = path.join(dir, entry.name);
      if (entry.isDirectory()) await walk(absolute, relative);
      else out[relative] = await readFile(absolute, "utf8");
    }
  };
  for (const scope of TREE_ROOTS) {
    const absolute = path.join(root, scope);
    let stat;
    try {
      stat = await readdir(absolute, { withFileTypes: true });
    } catch {
      // 不是目录：可能本身就是一个契约文件（approvals.json）
      try {
        out[scope] = await readFile(absolute, "utf8");
      } catch {
        // 不存在
      }
      continue;
    }
    if (stat) await walk(absolute, scope);
  }
  return normalizeTree(out);
}

/** journal 的 id / ts 每次写都不同：换成占位符再比。 */
function normalizeTree(tree) {
  const out = {};
  for (const [key, value] of Object.entries(tree)) {
    if (key.endsWith("/journal.jsonl")) {
      out[key] = value
        .split("\n")
        .map((line) =>
          line
            .replace(/"id":"[0-9a-f]{8}"/, '"id":"<id>"')
            .replace(/"ts":"[^"]*"/, '"ts":"<ts>"'),
        )
        .join("\n");
    } else {
      out[key] = value;
    }
  }
  return out;
}

/** 把响应体里的临时根换成占位符：JSON 里的反斜杠已转义，两种形态都替换。 */
function replaceRoot(text, root) {
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  return text.split(jsonRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
}

function buildUrl(baseUrl, testCase, root) {
  const url = new URL(`${baseUrl}${testCase.path}`);
  for (const [key, value] of Object.entries(testCase.query ?? {})) {
    url.searchParams.set(key, value.split(ROOT_PLACEHOLDER).join(root));
  }
  return url;
}

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-batch2-"));
  const token = TOKEN;
  try {
    await materializeTree(root, testCase.tree);
    if (testCase.session) await materializeSession(root, testCase.session);
    const env = buildEnv(root, token, testCase.env);
    const server = startNodeServer(env);
    let baseUrl;
    try {
      baseUrl = await server.ready;
      const headers = {};
      if (!testCase.anonymous) headers.authorization = `Bearer ${token}`;
      if (testCase.body !== undefined) headers["content-type"] = "application/json";
      const response = await fetch(buildUrl(baseUrl, testCase, root), {
        method: testCase.method,
        headers,
        body: testCase.body === undefined ? undefined : JSON.stringify(testCase.body),
      });
      const bodyText = replaceRoot(await response.text(), root);
      if (bodyText.includes(root) || bodyText.includes(JSON.stringify(root).slice(1, -1))) {
        throw new Error(`${testCase.name}: the response leaks the temporary root`);
      }
      return {
        status: response.status,
        contentType: response.headers.get("content-type"),
        cacheControl: response.headers.get("cache-control"),
        bodyText,
        tree: await readTree(root),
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
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases: recorded }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} cases to ${path
      .relative(repoRoot, casesPath)
      .split(path.sep)
      .join("/")}`,
  );
}

function firstDifference(expected, actual) {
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

function treeDifference(expected, actual) {
  const keys = new Set([...Object.keys(expected), ...Object.keys(actual)]);
  for (const key of [...keys].sort()) {
    if (expected[key] === actual[key]) continue;
    return `tree ${key} differs:\n  expected ${JSON.stringify(expected[key])}\n  actual   ${JSON.stringify(actual[key])}`;
  }
  return "";
}

async function check() {
  const expected = JSON.parse(await readFile(casesPath, "utf8"));
  if (expected.token !== TOKEN) throw new Error(`${casesPath} was recorded with another token`);
  let failures = 0;
  for (const testCase of expected.cases) {
    const actual = await recordCase(testCase);
    const want = testCase.expect;
    const problems = [];
    if (actual.status !== want.status) problems.push(`status ${actual.status} != ${want.status}`);
    for (const key of ["contentType", "cacheControl"]) {
      if (actual[key] !== want[key]) problems.push(`${key} ${actual[key]} != ${want[key]}`);
    }
    if (actual.bodyText !== want.bodyText) {
      problems.push(`body drifted\n${firstDifference(want.bodyText, actual.bodyText)}`);
    }
    if (JSON.stringify(actual.tree ?? {}) !== JSON.stringify(want.tree ?? {})) {
      problems.push(`tree drifted\n${treeDifference(want.tree ?? {}, actual.tree ?? {})}`);
    }
    if (problems.length) {
      failures += 1;
      console.error(`${testCase.name}:\n  ${problems.join("\n  ")}`);
      continue;
    }
    console.log(`ok ${testCase.name}`);
  }
  if (failures > 0) {
    throw new Error(`${failures} of ${expected.cases.length} cases drifted; re-run \`record\``);
  }
  console.log(`all ${expected.cases.length} cases match the recording byte for byte`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-routes-batch2-contract.mjs <record|check>");
  process.exitCode = 1;
}
