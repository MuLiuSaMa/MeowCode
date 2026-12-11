#!/usr/bin/env node
/**
 * 导入只读路由的契约 fixtures（`meowcode-rs/fixtures/import/`）：
 * `GET /import/sources` 与 `POST /import/plan`。
 *
 *   node scripts/rust-import-contract.mjs write     重新生成二进制 fixture（`bin/`）与用例表 `cases.json`
 *   node scripts/rust-import-contract.mjs record    用 Node 服务端逐个跑用例，把响应录到
 *                                                    `node/<name>.json`（先 `pnpm build:agent`）
 *
 * SQLite / zstd 这类二进制 fixture 落在 `bin/` 里，cases.json 只引用文件名：两边物化的是
 * **同一份字节**，不用各写一遍建表脚本，也不会因为两边 SQLite 版本不同而漂移。
 *
 * 这两条路由是**只读**的，所以不像 `rust-disk-contract.mjs` 那样还要比请求之后的文件树：
 * 响应体就是全部契约（键序、计数口径、400 文案、`key` 缺省）。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的树：homeDir 不一样，探测结果才互不干扰。
 *
 * `<root>` 是用例专属临时目录的占位符，出现在 body 里时由两边各自替换
 * （**替换必须在 `JSON.stringify` 之前做**，否则 Windows 的反斜杠会把 JSON 字符串打坏）。
 */
import { fork } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { DatabaseSync } from "node:sqlite";
import { zstdCompressSync } from "node:zlib";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "import");
const binariesDir = path.join(fixturesDir, "bin");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "import-contract-token";
const ROOT_PLACEHOLDER = "<root>";

const uuidA = "01a10f2d-f382-73e3-8743-14fe151203fa";
const uuidB = "01a10f32-a629-7053-8743-14fe151203fa";
const uuidC = "01a10f40-1111-7053-8743-14fe151203fa";
const uuidWb = "01a10f33-b629-7053-8743-14fe151203fa";
const uuidWb2 = "01a10f34-b629-7053-8743-14fe151203fa";

/** 生成一段 SQLite 库并回原始字节。 */
function sqliteBytes(setup) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "meow-import-db-"));
  try {
    const file = path.join(dir, "db.sqlite");
    const db = new DatabaseSync(file);
    try {
      setup(db);
    } finally {
      db.close();
    }
    return readFileSync(file);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

const file = (name) => ({ file: name });
const zstd = (text) => zstdCompressSync(Buffer.from(text, "utf8"));
const jsonl = (rows) => `${rows.map((row) => JSON.stringify(row)).join("\n")}\n`;

/** 真实的 Codex rollout（session_meta + developer/user/assistant 消息）。 */
function rolloutJsonl(uuid, cwd, userText, assistantText) {
  return jsonl([
    { timestamp: "2026-10-11T02:50:43Z", type: "session_meta", payload: { session_id: uuid, cwd } },
    {
      timestamp: "2026-10-11T02:50:43Z",
      type: "response_item",
      payload: { type: "message", role: "developer", content: [{ type: "input_text", text: "<user_instructions>skip me</user_instructions>" }] },
    },
    {
      timestamp: "2026-10-11T02:50:44Z",
      type: "response_item",
      payload: { type: "message", role: "user", content: [{ type: "input_text", text: userText }] },
    },
    {
      timestamp: "2026-10-11T02:51:00Z",
      type: "response_item",
      payload: { type: "message", role: "assistant", content: [{ type: "output_text", text: assistantText }] },
    },
  ]);
}

/** WorkBuddy 风格的对话 jsonl（首条是包裹上下文，真实提问在 <user_query> 里）。 */
function workBuddyJsonl(userText, assistantText, timestamp = 1792245106000) {
  return jsonl([
    {
      id: "m0",
      timestamp,
      type: "message",
      role: "user",
      content: [{ type: "input_text", text: '<system-reminder data-role="user-context">\nOS Version: win32\n</system-reminder>' }],
    },
    {
      id: "m1",
      timestamp: timestamp + 1,
      type: "message",
      role: "user",
      content: [
        {
          type: "input_text",
          text: `<system-reminder data-role="user-context">\nOS Version: win32\n</system-reminder>\n<user_query>${userText}</user_query>`,
        },
      ],
    },
    {
      id: "m2",
      timestamp: timestamp + 2,
      type: "message",
      role: "assistant",
      content: [{ type: "output_text", text: assistantText }],
    },
    { id: "m3", timestamp: timestamp + 3, type: "function_call", payload: {} },
  ]);
}

const CODEX_TOML = [
  "[mcp_servers]",
  "",
  "[mcp_servers.node_repl]",
  'type = "stdio"',
  "command = 'C:\\Program Files\\node.exe'",
  "",
  "[mcp_servers.node_repl.env]",
  'FOO = "bar"',
  "",
  "[mcp_servers.remote]",
  'url = "https://example.com/mcp"',
  "",
  "[mcp_servers.off]",
  "command = 'x.exe'",
  "enabled = false",
  "",
].join("\n");

const dshFrame = (obj) => zstdCompressSync(Buffer.from(`${JSON.stringify(obj)}\n`, "utf8"));

function dshTopLevelBytes() {
  return Buffer.concat([
    dshFrame({ type: "session", version: 4, id: "session-d1", createdAt: 1792245500000, cwd: "D:\\ws", isSeeded: false, delegationDepth: 0 }),
    zstdCompressSync(
      Buffer.from(
        jsonl([
          { type: "user/message", seq: 0, time: 1792245501000, data: { content: [{ type: "text", text: "修复主页打开文件夹没用" }], source: { kind: "user" }, role: "user", id: "u1" } },
          { type: "user/message", seq: 1, time: 1792245501500, data: { content: [{ type: "text", text: "Current runtime context." }], source: { kind: "context" }, role: "user", id: "u2" } },
          { type: "user/message", seq: 2, time: 1792245501600, data: { content: [{ type: "text", text: "<system-reminder>skill list</system-reminder>" }], source: { kind: "user" }, role: "user", id: "u3" } },
          { type: "assistant/message", seq: 3, time: 1792245502000, data: { turn: 1, step: 1, message: { role: "assistant", content: [{ type: "reasoning", text: "想一想" }, { type: "text", text: "已定位。" }] } } },
          { type: "session/title", seq: 4, time: 1792245502500, data: { title: "修复主页打开文件夹失效" } },
        ]),
        "utf8",
      ),
    ),
  ]);
}

// ---- 二进制 fixture：`write` 时生成到 `bin/`，cases.json 只引用文件名 ----

const BINARIES = {
  "qoder-main.sqlite": () =>
    sqliteBytes((db) => {
      db.exec(`
        CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title TEXT, cwd TEXT, created_at INTEGER, session_kind TEXT);
        CREATE TABLE chat_session_messages (session_id TEXT, message_id TEXT, sequence INTEGER, payload_json TEXT, role TEXT);
      `);
      const insert = db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)");
      insert.run("q-sess-1", "实现 worktree", "D:\\ws", 1792884701109, "standard");
      insert.run("q-side-1", "侧聊", "D:\\ws", 1792884702000, "sideChat");
    }),
  "qoderintl-main.sqlite": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title TEXT, cwd TEXT, created_at INTEGER, session_kind TEXT)");
      db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)").run(
        "qi-sess-1",
        "国际版会话",
        "D:\\ws",
        1792884703000,
        "standard",
      );
    }),
  "qoder-wrong-schema.sqlite": () => sqliteBytes((db) => db.exec("CREATE TABLE unrelated (a TEXT)")),
  "qoder-null-title.sqlite": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title TEXT, cwd TEXT, created_at INTEGER, session_kind TEXT)");
      const insert = db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)");
      insert.run("q-null", null, null, null, "standard");
      insert.run("q-blank", "   ", null, 1792884701109, "standard");
    }),
  "qoder-nonstring-title.sqlite": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title, cwd TEXT, created_at INTEGER, session_kind TEXT)");
      const insert = db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)");
      insert.run("q-ok", "正常", "D:\\ws", 1792884701109, "standard");
      // `row.title?.trim()` 在数字上抛 TypeError → 整批 map 作废
      insert.run("q-bad", 123, "D:\\ws", 1792884702000, "standard");
    }),
  "qoder-unsafe-integer.sqlite": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title TEXT, cwd TEXT, created_at INTEGER, session_kind TEXT)");
      const insert = db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)");
      insert.run("q-ok", "正常", "D:\\ws", 1792884701109, "standard");
      // node:sqlite 读不出超出 ±(2^53-1) 的整数 → `.all()` 抛 RangeError
      insert.run("q-big", "超大", "D:\\ws", 9007199254740993n, "standard");
    }),
  "workbuddy.sqlite": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, custom_title TEXT, cwd TEXT, created_at INTEGER, deleted_at INTEGER)");
      const insert = db.prepare("INSERT INTO sessions VALUES (?, ?, ?, ?, ?, ?)");
      insert.run(uuidWb, "实现 verify.ts", null, "D:\\ws", 1792245106521, null);
      insert.run(uuidWb2, "旧标题", "自定义标题", "D:\\ws", 1792245109000, null);
      insert.run("deleted-cid", "已删除会话", null, "D:\\ws", 1792245100000, 1792245110000);
    }),
  "workbuddy-integer-id.sqlite": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE sessions (id, title TEXT, custom_title TEXT, cwd TEXT, created_at INTEGER, deleted_at INTEGER)");
      db.prepare("INSERT INTO sessions VALUES (?, ?, ?, ?, ?, ?)").run(123, "数字 id", null, "D:\\ws", 1792245106521, null);
    }),
  "zcode-db.sqlite": () =>
    sqliteBytes((db) => {
      db.exec(`
        CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT,
          time_created INTEGER, time_updated INTEGER, time_deleted INTEGER, task_type TEXT);
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, sequence INTEGER, data TEXT);
        CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, sequence INTEGER, data TEXT);
      `);
      const insert = db.prepare("INSERT INTO session VALUES (?, ?, ?, ?, ?, ?, ?, ?)");
      insert.run("sess_z1", null, "调研汽水音乐歌单", "D:\\NexBox", 1792245106521, 1792245200000, null, "interactive");
      insert.run("sess_subagent_agent_z2", "sess_z1", "子代理会话", "D:\\NexBox", 1792245110000, 1792245120000, null, "subagent_child");
      insert.run("sess_z3", null, "已删除会话", "D:\\NexBox", 1792245120000, 1792245130000, 1792245140000, "interactive");
    }),
  "opencode.db": () =>
    sqliteBytes((db) => {
      db.exec(`
        CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
        CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
      `);
      const insert = db.prepare("INSERT INTO session_v2 VALUES (?, ?, ?, ?, ?, ?)");
      insert.run("ses_oc1", null, "接入音乐歌单接口", "D:\\ws", 1792245300000, 1792245400000);
      insert.run("ses_oc_sub", "ses_oc1", "子代理会话", "D:\\ws", 1792245310000, 1792245320000);
    }),
  "opencode-legacy.db": () =>
    sqliteBytes((db) => {
      db.exec("CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER)");
      const insert = db.prepare("INSERT INTO session VALUES (?, ?, ?, ?, ?, ?)");
      insert.run("ses_legacy1", null, "旧版 CLI 会话", "D:\\ws", 1792245300000, 1792245400000);
      insert.run("ses_legacy_sub", "ses_legacy1", "子代理", "D:\\ws", 1792245310000, 1792245320000);
    }),
  "dsh-session-d1.zstd": () => dshTopLevelBytes(),
  "dsh-session-d1-truncated.zstd": () => dshTopLevelBytes().subarray(0, 12),
  "dsh-subagent.zstd": () =>
    Buffer.concat([
      dshFrame({ type: "session", version: 4, id: "d2-subagent", createdAt: 1792245510000, cwd: "D:\\ws", isSeeded: false, origin: "subagent", parentSession: "session-d1", delegationDepth: 1 }),
    ]),
  "dsh-no-title.zstd": () =>
    Buffer.concat([
      dshFrame({ type: "session", version: 4, id: "session-d3", createdAt: 1792245600000, cwd: "D:\\ws", isSeeded: false, delegationDepth: 0 }),
    ]),
  "codex-rollout-a.zst": () => zstd(rolloutJsonl(uuidA, "D:\\ws", "现在修复主页的 音乐卡片", "已定位。")),
};

// ---- 各个来源的树片段 ----

const qoderSettings = JSON.stringify({
  mcpServers: {
    github: { url: "https://api.githubcopilot.com/mcp/", type: "http" },
    broken: {},
    emptyUrl: { url: "" },
  },
});

const qoderTree = {
  ".qoder/settings.json": qoderSettings,
  ".qoder/memory/MEMORY.md": "- [User profile](user-profile.md) — 用户画像\n- [Precision](feedback-precision.md) — 要精确\n",
  ".qoder/memory/user-profile.md": "用户喜欢简洁回复。\n",
  ".qoder/memory/feedback-precision.md": "---\ndescription: 要精确\n---\n正文。\n",
  ".qoder/plugins/cache/mkt/present/1.0/skills/present-skill/SKILL.md": "---\nname: present\n---\nbody\n",
  ".qoder/plugins/cache/mkt/plain/1.0/README.md": "no skills here\n",
  "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-main.sqlite"),
};

const workbuddyTree = (root = ".workbuddy") => ({
  [`${root}/connectors/default/mcp.json`]: JSON.stringify({
    mcpServers: {
      "connector:qq-mail": { url: "https://api.mail.qq.com/mcp", disabled: true },
      "connector:ima": { url: "https://ima.qq.com/mcp", type: "streamableHttp" },
    },
  }),
  [`${root}/user-u1-personal/MEMORY.md`]: "# WorkBuddy memory\n\n- likes tea\n",
  [`${root}/memory/u1_memory.md`]: "daily log\n",
  [`${root}/plugins/cache/mkt/doc/1.0.0/skills/wb-skill/SKILL.md`]: "body\n",
  [`${root}/projects/d-Test/${uuidWb}.jsonl`]: workBuddyJsonl("现在修复主页的 音乐卡片", "已定位。"),
  [`${root}/projects/d-Test/${uuidWb2}.jsonl`]: workBuddyJsonl("第二条会话", "已定位二。", 1792245200000),
  [`${root}/workbuddy.db`]: file("workbuddy.sqlite"),
});

const zcodeTree = {
  ".zcode/cli/db/db.sqlite": file("zcode-db.sqlite"),
  ".zcode/cli/memories/projects/nexbox-1c9a2ca44994b74f/memory/MEMORY.md": "- [Z 记忆](z-note.md) — z\n",
  ".zcode/cli/memories/projects/nexbox-1c9a2ca44994b74f/memory/z-note.md": "z memory body\n",
  ".zcode/cli/plugins/cache/zcode-plugins-official/github/0.1.4/skills/z-skill/SKILL.md": "z skill body\n",
};

const opencodeJsonc = [
  "{",
  "  // 注释要能剥掉",
  '  "$schema": "https://opencode.ai/config.json",',
  '  "mcp": {',
  '    "servers": {',
  '      "local-tool": { "type": "local", "command": ["node", "server.js"], "environment": { "FOO": "bar" } },',
  '      "remote-tool": { "type": "remote", "url": "https://example.com/mcp" },',
  '      "off": { "type": "remote", "url": "https://off.example/mcp", "disabled": true },',
  "    },",
  "  },",
  "}",
].join("\n");

const opencodeTree = {
  ".config/opencode/opencode.jsonc": opencodeJsonc,
  ".local/share/opencode/opencode.db": file("opencode.db"),
};

const dshTree = {
  ".dsh/sessions/--D-Test--/session-d1/session.v4.jsonl.zstd": file("dsh-session-d1.zstd"),
  ".dsh/sessions/--D-Test--/d2-subagent/session.v4.jsonl.zstd": file("dsh-subagent.zstd"),
};

const codexTree = () => ({
  ".codex/config.toml": CODEX_TOML,
  ".codex/memories/MEMORY.md": "- [Raw memories](raw_memories.md) — 原始记忆\n",
  ".codex/memories/raw_memories.md": "raw memory body\n",
  ".codex/skills/.system/builtin/SKILL.md": "system\n",
  [`.codex/sessions/2026/10/06/rollout-2026-10-06T11-12-20-${uuidA}.jsonl.zst`]: file("codex-rollout-a.zst"),
  [`.codex/sessions/2026/10/06/rollout-2026-10-06T11-13-39-${uuidB}.jsonl`]: "fake jsonl",
  ".codex/session_index.jsonl": jsonl([
    { id: uuidA, thread_name: "隐藏PawnIO驱动微软商店安装入口", updated_at: "2026-10-06T03:08:22.591Z" },
    { id: uuidB, updated_at: "2026-10-06T03:13:39.000Z" },
  ]),
});

const meowTarget = {
  ".meowcode/mcp.json": JSON.stringify({ mcpServers: { github: { url: "https://existing.example/mcp" } } }),
  ".meowcode/memory/MEMORY.md": "- [Existing](existing.md) — 已有条目\n",
  ".meowcode/memory/existing.md": "existing\n",
  ".meowcode/memory/user-profile.md": "已存在的同名记忆\n",
};

/** `rollout-<stamp>-<uuid>.jsonl` 的相对路径。 */
const rolloutFile = (uuid, stamp) => `.codex/sessions/2026/10/06/rollout-${stamp}-${uuid}.jsonl`;

/** 301 个会话：钉 `MAX_TASK_SESSIONS_PER_APPLY = 300` 这个上限。 */
function codexManyTree() {
  const tree = {};
  const indexLines = [];
  for (let i = 0; i < 301; i += 1) {
    // 必须是标准 8-4-4-4-12 的 36 位 uuid：`codexIdFromFileName` 取的是文件名末尾 36 位，
    // 和 `session_index.jsonl` 里的 id 对不上就只剩 mtime 排序，两次运行必然不同。
    const uuid = `01a10f2d-f382-73e3-8743-14fe1512${i.toString(16).padStart(4, "0")}`;
    const stamp = `2026-10-06T11-${String(Math.floor(i / 60)).padStart(2, "0")}-${String(i % 60).padStart(2, "0")}`;
    tree[rolloutFile(uuid, stamp)] = "fake jsonl";
    indexLines.push(
      JSON.stringify({
        id: uuid,
        thread_name: `会话 ${String(i).padStart(3, "0")}`,
        updated_at: `2026-10-06T03:${String(Math.floor(i / 60)).padStart(2, "0")}:${String(i % 60).padStart(2, "0")}.000Z`,
      }),
    );
  }
  tree[".codex/session_index.jsonl"] = `${indexLines.join("\n")}\n`;
  return tree;
}

const plan = (appId, groups) => ({ appId, groups });

/** 两侧都要跑的用例表。`tree` 是请求前的磁盘树，`homeDir` 相对 root（默认就是 root）。 */
const cases = [
  // ---- /import/sources：八个来源各自「未检测到」与「检测到」 ----
  { name: "sources.none-detected", method: "GET", path: "/import/sources", tree: {} },
  { name: "sources.home-missing", method: "GET", path: "/import/sources", tree: {}, homeDir: "missing-home" },
  { name: "sources.qoder", method: "GET", path: "/import/sources", tree: qoderTree },
  {
    name: "sources.qoderintl",
    method: "GET",
    path: "/import/sources",
    tree: { "AppData/Roaming/com.qoder.app.stable/main.sqlite": file("qoderintl-main.sqlite") },
  },
  { name: "sources.workbuddy", method: "GET", path: "/import/sources", tree: workbuddyTree(".workbuddy") },
  { name: "sources.workbuddyai", method: "GET", path: "/import/sources", tree: workbuddyTree(".workbuddy-ai") },
  { name: "sources.zcode", method: "GET", path: "/import/sources", tree: zcodeTree },
  { name: "sources.opencode", method: "GET", path: "/import/sources", tree: opencodeTree },
  { name: "sources.dsh", method: "GET", path: "/import/sources", tree: dshTree },
  { name: "sources.codex", method: "GET", path: "/import/sources", tree: codexTree() },
  {
    name: "sources.opencode.config-only",
    method: "GET",
    path: "/import/sources",
    tree: { ".config/opencode/opencode.jsonc": opencodeJsonc },
  },
  {
    name: "sources.opencode.db-only",
    method: "GET",
    path: "/import/sources",
    tree: { ".local/share/opencode/opencode.db": file("opencode.db") },
  },
  {
    name: "sources.opencode.legacy-db",
    method: "GET",
    path: "/import/sources",
    tree: { ".config/opencode/opencode.db": file("opencode-legacy.db") },
  },

  // ---- /import/sources：SQLite 缺库 / 损坏 / 表结构不对 ----
  {
    name: "sources.qoder.sqlite-missing",
    method: "GET",
    path: "/import/sources",
    tree: { ".qoder/settings.json": qoderSettings },
  },
  {
    name: "sources.qoder.sqlite-corrupt",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".qoder/settings.json": qoderSettings,
      "AppData/Roaming/com.qodercn.app.stable/main.sqlite": "this is definitely not a sqlite database file",
    },
  },
  {
    name: "sources.qoder.sqlite-wrong-schema",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".qoder/settings.json": qoderSettings,
      "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-wrong-schema.sqlite"),
    },
  },
  {
    name: "sources.qoderintl.sqlite-corrupt",
    method: "GET",
    path: "/import/sources",
    tree: { "AppData/Roaming/com.qoder.app.stable/main.sqlite": "not a database" },
  },
  {
    name: "sources.zcode.sqlite-corrupt",
    method: "GET",
    path: "/import/sources",
    tree: { ".zcode/cli/db/db.sqlite": "not a database" },
  },
  {
    name: "sources.opencode.db-corrupt",
    method: "GET",
    path: "/import/sources",
    tree: { ".local/share/opencode/opencode.db": "not a database" },
  },
  {
    name: "sources.workbuddy.db-corrupt",
    method: "GET",
    path: "/import/sources",
    tree: { ...workbuddyTree(".workbuddy"), ".workbuddy/workbuddy.db": "not a database" },
  },
  {
    name: "sources.workbuddy.db-missing",
    method: "GET",
    path: "/import/sources",
    tree: Object.fromEntries(
      Object.entries(workbuddyTree(".workbuddy")).filter(([key]) => key !== ".workbuddy/workbuddy.db"),
    ),
  },

  // ---- /import/sources：node:sqlite 的类型 / NULL 口径 ----
  {
    name: "sources.qoder.null-title-and-created-at",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".qoder/settings.json": qoderSettings,
      "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-null-title.sqlite"),
    },
  },
  {
    name: "sources.qoder.non-string-title-drops-the-whole-table",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".qoder/settings.json": qoderSettings,
      "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-nonstring-title.sqlite"),
    },
  },
  {
    name: "sources.qoder.unsafe-integer-drops-the-whole-table",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".qoder/settings.json": qoderSettings,
      "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-unsafe-integer.sqlite"),
    },
  },
  {
    name: "sources.workbuddy.integer-id-never-matches-a-file",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".workbuddy/projects/d-Test/123.jsonl": workBuddyJsonl("数字 id", "回复。"),
      ".workbuddy/workbuddy.db": file("workbuddy-integer-id.sqlite"),
    },
  },

  // ---- /import/sources：zstd / TOML / JSONC 失败口径 ----
  {
    name: "sources.dsh.zstd-corrupt",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".dsh/sessions/--D-Test--/session-bad/session.v4.jsonl.zstd": "this is not a zstd frame at all",
    },
  },
  {
    name: "sources.dsh.zstd-truncated",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".dsh/sessions/--D-Test--/session-trunc/session.v4.jsonl.zstd": file("dsh-session-d1-truncated.zstd"),
    },
  },
  {
    name: "sources.dsh.mixed-good-and-bad",
    method: "GET",
    path: "/import/sources",
    tree: {
      ...dshTree,
      ".dsh/sessions/--D-Test--/session-bad/session.v4.jsonl.zstd": "garbage",
      ".dsh/sessions/--D-Test--/session-d3/session.v4.jsonl.zstd": file("dsh-no-title.zstd"),
    },
  },
  {
    name: "sources.codex.toml-broken",
    method: "GET",
    path: "/import/sources",
    tree: { ...codexTree(), ".codex/config.toml": "[mcp_servers\nbroken = " },
  },
  {
    name: "sources.codex.toml-missing",
    method: "GET",
    path: "/import/sources",
    tree: Object.fromEntries(
      Object.entries(codexTree()).filter(([key]) => key !== ".codex/config.toml"),
    ),
  },
  {
    name: "sources.qoder.settings-broken",
    method: "GET",
    path: "/import/sources",
    tree: { ".qoder/settings.json": "{ not json" },
  },
  {
    name: "sources.opencode.jsonc-broken",
    method: "GET",
    path: "/import/sources",
    tree: { ".config/opencode/opencode.jsonc": "{ /* unterminated" },
  },
  {
    name: "sources.opencode.json-fallback",
    method: "GET",
    path: "/import/sources",
    tree: {
      ".config/opencode/opencode.json": JSON.stringify({
        mcp: { servers: { "json-only": { type: "remote", url: "https://example.com/mcp" } } },
      }),
    },
  },

  // ---- /import/plan：两条 400 ----
  { name: "plan.appid-invalid", method: "POST", path: "/import/plan", body: plan("nope", ["mcp"]), tree: {} },
  { name: "plan.appid-missing", method: "POST", path: "/import/plan", body: { groups: ["mcp"] }, tree: {} },
  { name: "plan.appid-wrong-case", method: "POST", path: "/import/plan", body: plan("Qoder", ["mcp"]), tree: {} },
  { name: "plan.appid-number", method: "POST", path: "/import/plan", body: { appId: 1, groups: ["mcp"] }, tree: {} },
  { name: "plan.body-empty", method: "POST", path: "/import/plan", tree: {} },
  { name: "plan.body-null", method: "POST", path: "/import/plan", body: "null", tree: {} },
  { name: "plan.body-array", method: "POST", path: "/import/plan", body: "[]", tree: {} },
  { name: "plan.groups-empty", method: "POST", path: "/import/plan", body: plan("qoder", []), tree: {} },
  { name: "plan.groups-missing", method: "POST", path: "/import/plan", body: { appId: "qoder" }, tree: {} },
  { name: "plan.groups-not-array", method: "POST", path: "/import/plan", body: plan("qoder", "mcp"), tree: {} },
  { name: "plan.groups-all-unknown", method: "POST", path: "/import/plan", body: plan("qoder", ["nope", 1, null]), tree: {} },

  // ---- /import/plan：groups 过滤口径 ----
  {
    name: "plan.groups-mixed-unknown",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["nope", "mcp", 1, "memory"]),
    tree: { ...qoderTree, ...meowTarget },
  },
  {
    name: "plan.groups-duplicates",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp", "mcp", "memory", "memory"]),
    tree: { ...qoderTree, ...meowTarget },
  },

  // ---- /import/plan：八个来源 ----
  {
    name: "plan.qoder.all",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp", "memory", "skills", "tasks"]),
    tree: { ...qoderTree, ...meowTarget },
  },
  {
    name: "plan.qoder.mcp-only-has-no-key",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp"]),
    tree: { ...qoderTree, ...meowTarget },
  },
  {
    name: "plan.qoder.no-meowcode-target",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp", "memory", "skills", "tasks"]),
    tree: qoderTree,
  },
  {
    name: "plan.qoderintl.tasks",
    method: "POST",
    path: "/import/plan",
    body: plan("qoderintl", ["mcp", "memory", "skills", "tasks"]),
    tree: { "AppData/Roaming/com.qoder.app.stable/main.sqlite": file("qoderintl-main.sqlite") },
  },
  {
    name: "plan.workbuddy.all",
    method: "POST",
    path: "/import/plan",
    body: plan("workbuddy", ["mcp", "memory", "skills", "tasks"]),
    tree: workbuddyTree(".workbuddy"),
  },
  {
    name: "plan.workbuddyai.all",
    method: "POST",
    path: "/import/plan",
    body: plan("workbuddyai", ["mcp", "memory", "skills", "tasks"]),
    tree: workbuddyTree(".workbuddy-ai"),
  },
  {
    name: "plan.workbuddy.tasks-without-db",
    method: "POST",
    path: "/import/plan",
    body: plan("workbuddy", ["tasks"]),
    tree: Object.fromEntries(
      Object.entries(workbuddyTree(".workbuddy")).filter(([key]) => key !== ".workbuddy/workbuddy.db"),
    ),
  },
  {
    name: "plan.zcode.all",
    method: "POST",
    path: "/import/plan",
    body: plan("zcode", ["mcp", "memory", "skills", "tasks"]),
    tree: zcodeTree,
  },
  {
    name: "plan.opencode.all",
    method: "POST",
    path: "/import/plan",
    body: plan("opencode", ["mcp", "memory", "skills", "tasks"]),
    tree: opencodeTree,
  },
  {
    name: "plan.opencode.legacy-db",
    method: "POST",
    path: "/import/plan",
    body: plan("opencode", ["mcp", "memory", "skills", "tasks"]),
    tree: {
      ".config/opencode/opencode.jsonc": opencodeJsonc,
      ".config/opencode/opencode.db": file("opencode-legacy.db"),
    },
  },
  {
    name: "plan.dsh.all",
    method: "POST",
    path: "/import/plan",
    body: plan("dsh", ["mcp", "memory", "skills", "tasks"]),
    tree: dshTree,
  },
  {
    name: "plan.codex.all",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["mcp", "memory", "skills", "tasks"]),
    tree: codexTree(),
  },
  {
    name: "plan.codex.tasks-only",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: codexTree(),
  },
  {
    name: "plan.codex.toml-broken",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["mcp"]),
    tree: { ...codexTree(), ".codex/config.toml": "[mcp_servers\nbroken = " },
  },

  // ---- /import/plan：排序 / 上限 / 去重 ----
  {
    name: "plan.codex.tasks-sorted-by-updated-at",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: {
      ".codex/session_index.jsonl": jsonl([
        { id: uuidA, thread_name: "最早的", updated_at: "2026-10-06T01:00:00.000Z" },
        { id: uuidB, thread_name: "最新的", updated_at: "2026-10-06T05:00:00.000Z" },
        { id: uuidC, thread_name: "中间的", updated_at: "2026-10-06T03:00:00.000Z" },
      ]),
      [rolloutFile(uuidA, "2026-10-06T11-12-20")]: "fake jsonl",
      [rolloutFile(uuidB, "2026-10-06T11-13-39")]: "fake jsonl",
      [rolloutFile(uuidC, "2026-10-06T11-14-40")]: "fake jsonl",
    },
  },
  {
    name: "plan.codex.tasks-invalid-updated-at-keeps-file-order",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: {
      ".codex/session_index.jsonl": jsonl([
        { id: uuidA, thread_name: "坏时间", updated_at: "not-a-date" },
        { id: uuidB, thread_name: "好时间", updated_at: "2026-10-06T05:00:00.000Z" },
      ]),
      [rolloutFile(uuidA, "2026-10-06T11-12-20")]: "fake jsonl",
      [rolloutFile(uuidB, "2026-10-06T11-13-39")]: "fake jsonl",
    },
  },
  {
    name: "plan.codex.tasks-skips-bad-file-names",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: {
      ".codex/session_index.jsonl": "",
      ".codex/sessions/2026/10/06/rollout-too-short.jsonl": "fake jsonl",
      ".codex/sessions/2026/10/06/rollout-2026-10-06T11-12-20-not-a-uuid.jsonl": "fake jsonl",
      [rolloutFile(uuidA, "2026-10-06T11-12-20")]: "fake jsonl",
    },
  },
  {
    name: "plan.codex.tasks-caps-at-300",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: codexManyTree(),
  },
  {
    name: "plan.tasks-already-imported-are-skipped",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: {
      ...codexTree(),
      "sessions/2026-01-01T00-00-00-000Z.jsonl": `${JSON.stringify({ type: "session", version: 1, id: "s1", cwd: "D:\\ws", createdAt: "2026-01-01T00:00:00.000Z", description: `codex:${uuidA}` })}\n`,
    },
  },
  {
    name: "plan.tasks-session-header-without-description",
    method: "POST",
    path: "/import/plan",
    body: plan("codex", ["tasks"]),
    tree: {
      ...codexTree(),
      // 会话文件必须是服务端启动时能 restore 的形状（带 cwd），否则 Node 直接起不来；
      // 首行坏掉 / `type !== "session"` 这两条口径由 meow-import 的单测钉。
      "sessions/a.jsonl": `${JSON.stringify({ type: "session", version: 1, id: "s1", cwd: "D:\\ws", createdAt: "2026-01-01T00:00:00.000Z" })}\n`,
      "sessions/b.jsonl": `${JSON.stringify({ type: "session", version: 1, id: "s2", cwd: "D:\\ws", createdAt: "2026-01-01T00:00:00.000Z", description: "codex:别的" })}\n`,
      "sessions/notes.txt": "ignored",
    },
  },

  // ---- /import/plan：对象键序（数组索引键在前）----
  {
    name: "plan.mcp-key-order-follows-js-objects",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp"]),
    tree: {
      ".qoder/settings.json": JSON.stringify({
        mcpServers: {
          zeta: { url: "https://z.example/mcp" },
          "2": { url: "https://2.example/mcp" },
          alpha: { url: "https://a.example/mcp" },
          "1": { url: "https://1.example/mcp" },
        },
      }),
    },
  },
  {
    name: "plan.mcp-skips-falsy-existing-entries",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp"]),
    tree: {
      ".qoder/settings.json": JSON.stringify({
        mcpServers: {
          present: { url: "https://p.example/mcp" },
          nulled: { url: "https://n.example/mcp" },
          empty: { url: "https://e.example/mcp" },
        },
      }),
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { present: { url: "x" }, nulled: null, empty: "" } }),
    },
  },
  {
    name: "plan.mcp-target-is-an-array",
    method: "POST",
    path: "/import/plan",
    body: plan("qoder", ["mcp"]),
    tree: {
      ".qoder/settings.json": JSON.stringify({
        mcpServers: { "0": { url: "https://zero.example/mcp" }, named: { url: "https://n.example/mcp" } },
      }),
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: [{ url: "https://already.example/mcp" }] }),
    },
  },
];

// ---- write ----

async function writeFixtures() {
  await mkdir(binariesDir, { recursive: true });
  for (const [name, generate] of Object.entries(BINARIES)) {
    await writeFile(path.join(binariesDir, name), generate());
  }
  await writeFile(
    path.join(fixturesDir, "cases.json"),
    `${JSON.stringify({ token: TOKEN, rootPlaceholder: ROOT_PLACEHOLDER, cases }, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `wrote ${Object.keys(BINARIES).length} binaries and ${cases.length} import cases to meowcode-rs/fixtures/import`,
  );
}

// ---- record ----

/** 不继承外层环境里的 MEOWCODE_*，home / 会话目录都指向临时目录：量的是服务端本身。 */
function buildEnv(root, token, homeDir) {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("MEOWCODE_") && key !== "ELECTRON_RUN_AS_NODE") env[key] = value;
  }
  return {
    ...env,
    MEOWCODE_HOME_DIR: homeDir,
    USERPROFILE: homeDir,
    HOME: homeDir,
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

/** `tree` 的值要么是文本，要么是 `{ file }`（指向 `bin/` 里的二进制 fixture）。 */
async function materialize(root, tree) {
  for (const [relative, content] of Object.entries(tree)) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    if (typeof content === "string") await writeFile(file, content, "utf8");
    else await writeFile(file, await readFile(path.join(binariesDir, content.file)));
  }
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

/** 响应里万一带出绝对路径（这两条路由不带），统一换成占位符再比。 */
function normalizeBody(value, root) {
  if (Array.isArray(value)) return value.map((item) => normalizeBody(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, normalizeBody(item, root)]),
    );
  }
  if (typeof value === "string" && value.startsWith(root)) {
    return ROOT_PLACEHOLDER + value.slice(root.length);
  }
  return value;
}

async function record() {
  const table = JSON.parse(await readFile(path.join(fixturesDir, "cases.json"), "utf8"));
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of table.cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-import-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase.tree ?? {});
      const homeDir = testCase.homeDir ? path.join(root, testCase.homeDir) : root;

      const server = startNodeServer(buildEnv(root, table.token, homeDir));
      const baseUrl = await server.ready;

      const init = {
        method: testCase.method,
        headers: { authorization: `Bearer ${table.token}` },
      };
      if (testCase.body !== undefined) {
        init.headers["content-type"] = "application/json";
        // 字符串 body 原样发（`null` / `[]` 这类非对象 body 要能发出去）
        init.body =
          typeof testCase.body === "string"
            ? testCase.body
            : JSON.stringify(substituteDeep(testCase.body, root));
      }
      const response = await fetch(`${baseUrl}${testCase.path}`, init);
      const text = await response.text();
      await writeFile(
        path.join(recordings, `${testCase.name}.json`),
        `${JSON.stringify(
          {
            status: response.status,
            contentType: response.headers.get("content-type"),
            cacheControl: response.headers.get("cache-control"),
            body: normalizeBody(text ? JSON.parse(text) : null, root),
          },
          null,
          2,
        )}\n`,
        "utf8",
      );
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  console.log(`recorded ${table.cases.length} import cases from the Node server to meowcode-rs/fixtures/import/node`);
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-import-contract.mjs <write|record>");
  process.exitCode = 1;
}
