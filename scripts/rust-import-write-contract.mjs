#!/usr/bin/env node
/**
 * 导入**写**路由的契约 fixtures（`meowcode-rs/fixtures/import-write/`）：
 * `POST /import/apply-one` 与 `POST /import/apply`。
 *
 *   node scripts/rust-import-write-contract.mjs write    重新生成二进制 fixture（`bin/`）与用例表 `cases.json`
 *   node scripts/rust-import-write-contract.mjs record   用 Node 服务端逐个跑用例，把响应与
 *                                                        **请求之后的文件树**录到 `node/<name>.json`
 *
 * 与 `scripts/rust-import-contract.mjs` 的分工：那一份守只读的两条路由（响应体就是全部契约），
 * 这一份守写的两条——写路径除了响应还要比**文件树**：记忆文件复制 + `MEMORY.md` 追加、技能目录
 * 复制（`node_modules` / `.git` 过滤）+ manual 标记、`mcp.json` 的键序、会话 `.jsonl` 与
 * `index.json`，全都只体现在树上。
 *
 * 钩子这一层两边各验一半：
 *  - Rust 侧（`meow-server/tests/import_write_contract.rs`）按用例表里的 `expectHooks` 断言帧
 *    确实发出、按什么顺序发；
 *  - Node 侧不发帧（它 `await reloadAfterMcpChange()` / `invalidateInstructions()` 同步做完才回
 *    响应），所以 `expectHooks` 是期望值而不是录制。**这个时序差异是照实记录的**：Rust 写完盘
 *    就 fire-and-forget 发帧、立刻回响应，不等 Node 确认。
 *
 * 每条用例都用一个全新的 Node 进程 + 一份全新的树：写用例会改盘，复用会让顺序影响结果。
 *
 * `<root>` 是用例专属临时目录的占位符，出现在 body 里时由两边各自替换
 * （**替换必须在 `JSON.stringify` 之前做**，否则 Windows 的反斜杠会把 JSON 字符串打坏）。
 */
import { fork, execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { DatabaseSync } from "node:sqlite";
import { zstdCompressSync } from "node:zlib";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "import-write");
const binariesDir = path.join(fixturesDir, "bin");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "import-write-contract-token";
const ROOT_PLACEHOLDER = "<root>";

const uuidA = "01a10f2d-f382-73e3-8743-14fe151203fa";
const uuidB = "01a10f32-a629-7053-8743-14fe151203fa";
const uuidWb = "01a10f33-b629-7053-8743-14fe151203fa";

/** 生成一段 SQLite 库并回原始字节。 */
function sqliteBytes(setup) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "meow-import-write-db-"));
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
      payload: {
        type: "message",
        role: "developer",
        content: [{ type: "input_text", text: "<user_instructions>skip me</user_instructions>" }],
      },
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
      content: [
        { type: "input_text", text: '<system-reminder data-role="user-context">\nOS Version: win32\n</system-reminder>' },
      ],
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

const dshFrame = (obj) => zstdCompressSync(Buffer.from(`${JSON.stringify(obj)}\n`, "utf8"));

function dshTopLevelBytes() {
  return Buffer.concat([
    dshFrame({
      type: "session",
      version: 4,
      id: "session-d1",
      createdAt: 1792245500000,
      cwd: "D:\\ws",
      isSeeded: false,
      delegationDepth: 0,
    }),
    zstdCompressSync(
      Buffer.from(
        jsonl([
          {
            type: "user/message",
            seq: 0,
            time: 1792245501000,
            data: { content: [{ type: "text", text: "修复主页打开文件夹没用" }], source: { kind: "user" }, role: "user", id: "u1" },
          },
          {
            type: "user/message",
            seq: 1,
            time: 1792245501500,
            data: { content: [{ type: "text", text: "Current runtime context." }], source: { kind: "context" }, role: "user", id: "u2" },
          },
          {
            type: "user/message",
            seq: 2,
            time: 1792245501600,
            data: { content: [{ type: "text", text: "<system-reminder>skill list</system-reminder>" }], source: { kind: "user" }, role: "user", id: "u3" },
          },
          {
            type: "assistant/message",
            seq: 3,
            time: 1792245502000,
            data: { turn: 1, step: 1, message: { role: "assistant", content: [{ type: "reasoning", text: "想一想" }, { type: "text", text: "已定位。" }] } },
          },
          { type: "session/title", seq: 4, time: 1792245502500, data: { title: "修复主页打开文件夹失效" } },
        ]),
        "utf8",
      ),
    ),
  ]);
}

/** 只有会话头、没有正文 → 落 stub。 */
function dshHeaderOnlyBytes() {
  return Buffer.concat([
    dshFrame({
      type: "session",
      version: 4,
      id: "session-d2",
      createdAt: 1792245600000,
      cwd: "D:\\ws",
      isSeeded: false,
      delegationDepth: 0,
    }),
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
      const message = db.prepare("INSERT INTO chat_session_messages VALUES (?, ?, ?, ?, ?)");
      message.run("q-sess-1", "m1", 0, JSON.stringify({ role: "user", text: "现在修复主页" }), "user");
      message.run(
        "q-sess-1",
        "m2",
        1,
        JSON.stringify({
          role: "assistant",
          parts: [
            { type: "thinking", text: "想一想" },
            { type: "text", text: "已定位。" },
          ],
        }),
        "assistant",
      );
      message.run("q-sess-1", "m3", 2, JSON.stringify({ role: "user", text: "<system-reminder>跳过</system-reminder>" }), "user");
      message.run("q-sess-1", "m4", 3, JSON.stringify({ role: "system", text: "系统消息" }), "system");
      message.run("q-sess-1", "m5", 4, "这不是 JSON", "user");
    }),
  /** 会话自带的 cwd 是 `C:\`（一定存在）→ 会话归属来源项目而不是当前工作区。 */
  "qoder-cwd-root.sqlite": () =>
    sqliteBytes((db) => {
      db.exec(`
        CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title TEXT, cwd TEXT, created_at INTEGER, session_kind TEXT);
        CREATE TABLE chat_session_messages (session_id TEXT, message_id TEXT, sequence INTEGER, payload_json TEXT, role TEXT);
      `);
      db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)").run(
        "q-root-1",
        "根目录会话",
        "C:\\",
        1792884705000,
        "standard",
      );
      db.prepare("INSERT INTO chat_session_messages VALUES (?, ?, ?, ?, ?)").run(
        "q-root-1",
        "m1",
        0,
        JSON.stringify({ role: "user", text: "在根目录跑一次" }),
        "user",
      );
    }),
  /** `chat_session_messages` 一行都没有 → 落 stub。 */
  "qoder-empty.sqlite": () =>
    sqliteBytes((db) => {
      db.exec(`
        CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, title TEXT, cwd TEXT, created_at INTEGER, session_kind TEXT);
        CREATE TABLE chat_session_messages (session_id TEXT, message_id TEXT, sequence INTEGER, payload_json TEXT, role TEXT);
      `);
      db.prepare("INSERT INTO chat_sessions VALUES (?, ?, ?, ?, ?)").run(
        "q-empty-1",
        "没有正文的会话",
        null,
        1792884709000,
        "standard",
      );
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
      const message = db.prepare("INSERT INTO message VALUES (?, ?, ?, ?)");
      message.run("msg_1", "sess_z1", 0, JSON.stringify({ role: "user" }));
      message.run("msg_2", "sess_z1", 1, JSON.stringify({ role: "assistant" }));
      message.run("msg_3", "sess_z1", 2, JSON.stringify({ role: "user" }));
      const part = db.prepare("INSERT INTO part VALUES (?, ?, ?, ?)");
      part.run("prt_1", "msg_1", 0, JSON.stringify({ type: "text", text: "帮我调研汽水音乐" }));
      part.run("prt_2", "msg_2", 0, JSON.stringify({ type: "reasoning", text: "先想一下" }));
      part.run("prt_3", "msg_2", 1, JSON.stringify({ type: "text", text: "已调研完。" }));
      part.run("prt_4", "msg_3", 0, JSON.stringify({ type: "text", text: "<system-reminder>注入</system-reminder>" }));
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
      const message = db.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?, ?)");
      message.run("sm1", "ses_oc1", "user", 0, 1, 1, JSON.stringify({ text: "接入歌单接口" }));
      message.run(
        "sm2",
        "ses_oc1",
        "assistant",
        1,
        2,
        2,
        JSON.stringify({
          content: [
            { type: "reasoning", text: "想" },
            { type: "text", text: "已接入。" },
          ],
        }),
      );
      message.run("sm3", "ses_oc1", "synthetic", 2, 3, 3, JSON.stringify({}));
      message.run("sm4", "ses_oc1", "user", 3, 4, 4, JSON.stringify({ text: "<system-reminder>跳过</system-reminder>" }));
    }),
  "opencode-legacy.db": () =>
    sqliteBytes((db) => {
      db.exec(`
        CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER);
        CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT, time_created INTEGER);
      `);
      db.prepare("INSERT INTO session VALUES (?, ?, ?, ?, ?, ?)").run(
        "ses_legacy1",
        null,
        "旧版 CLI 会话",
        "D:\\ws",
        1792245300000,
        1792245400000,
      );
      const message = db.prepare("INSERT INTO message VALUES (?, ?, ?, ?)");
      message.run("lm1", "ses_legacy1", JSON.stringify({ role: "user" }), 10);
      message.run("lm2", "ses_legacy1", JSON.stringify({ role: "assistant" }), 20);
      const part = db.prepare("INSERT INTO part VALUES (?, ?, ?, ?)");
      part.run("lp1", "lm1", JSON.stringify({ type: "text", text: "旧版提问" }), 11);
      part.run("lp2", "lm2", JSON.stringify({ type: "text", text: "旧版回答" }), 21);
    }),
  "workbuddy.sqlite": () =>
    sqliteBytes((db) => {
      db.exec(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, custom_title TEXT, cwd TEXT, created_at INTEGER, deleted_at INTEGER)",
      );
      const insert = db.prepare("INSERT INTO sessions VALUES (?, ?, ?, ?, ?, ?)");
      insert.run(uuidWb, "实现 verify.ts", null, "D:\\ws", 1792245106521, null);
      insert.run("deleted-cid", "已删除会话", null, "D:\\ws", 1792245100000, 1792245110000);
    }),
  "dsh-session-d1.zstd": () => dshTopLevelBytes(),
  "dsh-session-d2.zstd": () => dshHeaderOnlyBytes(),
  "codex-rollout-a.zst": () => zstd(rolloutJsonl(uuidA, "D:\\ws", "现在修复主页的 音乐卡片", "已定位。")),
  /** 只有 session_meta：正文解析不出消息 → 落 stub。 */
  "codex-rollout-meta.zst": () =>
    zstd(jsonl([{ timestamp: "2026-10-11T02:50:43Z", type: "session_meta", payload: { session_id: uuidB, cwd: "D:\\ws" } }])),
};

// ---- 各个来源的树片段 ----

/** 只用 url 型连接器：`reloadAfterMcpChange()` 不会去拉起子进程。 */
const qoderSettings = JSON.stringify({
  mcpServers: {
    github: { url: "https://api.githubcopilot.com/mcp/", type: "http" },
    broken: {},
    emptyUrl: { url: "" },
  },
});

const qoderMcpTree = { ".qoder/settings.json": qoderSettings };

const qoderMemoryTree = {
  ".qoder/memory/MEMORY.md": "- [User profile](user-profile.md) — 用户画像\n- [Precision](feedback-precision.md) — 要精确\n",
  ".qoder/memory/user-profile.md": "用户喜欢简洁回复。\n",
  ".qoder/memory/feedback-precision.md": "---\ndescription: 要精确\n---\n正文。\n",
};

const qoderSkillTree = {
  ".qoder/plugins/cache/mkt/present/1.0/skills/present-skill/SKILL.md": "---\nname: present\n---\nbody\n",
  ".qoder/plugins/cache/mkt/present/1.0/skills/present-skill/reference/notes.md": "参考\n",
  ".qoder/plugins/cache/mkt/present/1.0/skills/present-skill/node_modules/dep/index.js": "不该被复制\n",
  ".qoder/plugins/cache/mkt/present/1.0/skills/present-skill/.git/config": "不该被复制\n",
  ".qoder/plugins/cache/mkt/plain/1.0/README.md": "no skills here\n",
};

const qoderTasksTree = {
  "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-main.sqlite"),
};

const qoderAllTree = {
  ...qoderMcpTree,
  ...qoderMemoryTree,
  ...qoderSkillTree,
  ...qoderTasksTree,
};

const workbuddyTree = {
  ".workbuddy/connectors/default/mcp.json": JSON.stringify({
    mcpServers: {
      "connector:qq-mail": { url: "https://api.mail.qq.com/mcp", disabled: true },
      "connector:ima": { url: "https://ima.qq.com/mcp", type: "streamableHttp" },
    },
  }),
  ".workbuddy/user-u1-personal/MEMORY.md": "# WorkBuddy memory\n\n- likes tea\n",
  ".workbuddy/memory/u1_memory.md": "daily log\n",
  ".workbuddy/plugins/cache/mkt/doc/1.0.0/skills/wb-skill/SKILL.md": "body\n",
  [`.workbuddy/projects/d-Test/${uuidWb}.jsonl`]: workBuddyJsonl("现在修复主页的 音乐卡片", "已定位。"),
  ".workbuddy/workbuddy.db": file("workbuddy.sqlite"),
};

const zcodeTree = {
  ".zcode/cli/db/db.sqlite": file("zcode-db.sqlite"),
  ".zcode/cli/memories/projects/nexbox-1c9a2ca44994b74f/memory/MEMORY.md": "- [Z 记忆](z-note.md) — z\n",
  ".zcode/cli/memories/projects/nexbox-1c9a2ca44994b74f/memory/z-note.md": "z memory body\n",
  ".zcode/cli/plugins/cache/zcode-plugins-official/github/0.1.4/skills/z-skill/SKILL.md": "z skill body\n",
};

const opencodeTree = {
  ".config/opencode/opencode.jsonc": [
    "{",
    "  // 注释要能剥掉",
    '  "$schema": "https://opencode.ai/config.json",',
    '  "mcp": {',
    '    "servers": {',
    '      "remote-tool": { "type": "remote", "url": "https://example.com/mcp" },',
    '      "off": { "type": "remote", "url": "https://off.example/mcp", "disabled": true },',
    "    },",
    "  },",
    "}",
  ].join("\n"),
  ".local/share/opencode/opencode.db": file("opencode.db"),
};

const opencodeLegacyTree = {
  ".config/opencode/opencode.db": file("opencode-legacy.db"),
};

const dshTree = {
  ".dsh/sessions/--D-Test--/session-d1/session.v4.jsonl.zstd": file("dsh-session-d1.zstd"),
};

const dshStubTree = {
  ".dsh/sessions/--D-Test--/session-d2/session.v4.jsonl.zstd": file("dsh-session-d2.zstd"),
};

const codexTree = {
  ".codex/config.toml": ["[mcp_servers]", "", "[mcp_servers.remote]", 'url = "https://example.com/mcp"', ""].join("\n"),
  ".codex/memories/MEMORY.md": "- [Raw memories](raw_memories.md) — 原始记忆\n",
  ".codex/memories/raw_memories.md": "raw memory body\n",
  ".codex/skills/.system/builtin/SKILL.md": "system\n",
  [`.codex/sessions/2026/10/06/rollout-2026-10-06T11-12-20-${uuidA}.jsonl.zst`]: file("codex-rollout-a.zst"),
  ".codex/session_index.jsonl": jsonl([
    { id: uuidA, thread_name: "隐藏PawnIO驱动微软商店安装入口", updated_at: "2026-10-06T03:08:22.591Z" },
  ]),
};

const codexStubTree = {
  [`.codex/sessions/2026/10/06/rollout-2026-10-06T11-13-39-${uuidB}.jsonl.zst`]: file("codex-rollout-meta.zst"),
  ".codex/session_index.jsonl": jsonl([{ id: uuidB, updated_at: "2026-10-06T03:13:39.000Z" }]),
};

/** 目标侧已有的内容：`mcp.json` / 记忆 / 技能 / 已导入的会话。 */
const meowTarget = {
  ".meowcode/mcp.json": JSON.stringify({ mcpServers: { github: { url: "https://existing.example/mcp" } } }),
  ".meowcode/memory/MEMORY.md": "- [Existing](existing.md) — 已有条目\n",
  ".meowcode/memory/existing.md": "existing\n",
  ".meowcode/memory/user-profile.md": "已存在的同名记忆\n",
};

const meowSkillTarget = {
  ".meowcode/skills/present-skill/SKILL.md": "已经在的技能\n",
};

/** 一条已经导入过的会话：文件头里 `description` 就是幂等 key。 */
const importedSession = (key) =>
  `${JSON.stringify({
    type: "session",
    version: 2,
    id: "00000000-0000-4000-8000-000000000001",
    cwd: "D:\\ws",
    createdAt: "2026-10-17T13:51:46.521Z",
    description: key,
  })}\n`;

const IMPORTED_SESSION_FILE = "2026-10-17T13-51-46-521Z_D-ws.jsonl";
const IMPORTED_SESSION_KEY = "qoder-chat:q-sess-1";
const IMPORTED_SESSION_TEXT = importedSession(IMPORTED_SESSION_KEY);

/**
 * Node 服务端启动时会对账一次会话索引（`listSessions`），所以「盘上已经有会话文件」的用例
 * 必须自带一份 `index.json`：否则 Node 那边凭空多出一个文件，Rust 这边没有。两边都把
 * `mtimeMs` 归一化掉，`size` 由会话文件的真实字节数算出来。
 */
const IMPORTED_SESSION_INDEX = JSON.stringify({
  version: 1,
  files: {
    [IMPORTED_SESSION_FILE]: {
      id: "00000000-0000-4000-8000-000000000001",
      cwd: "D:\\ws",
      createdAt: "2026-10-17T13:51:46.521Z",
      updatedAt: "2026-10-17T13:51:46.521Z",
      title: null,
      messageCount: 0,
      size: Buffer.byteLength(IMPORTED_SESSION_TEXT, "utf8"),
      mtimeMs: 0,
    },
  },
});

/** 「会话已经导入过」的树片段：会话文件 + 索引。 */
const importedSessionTree = {
  [`sessions/${IMPORTED_SESSION_FILE}`]: IMPORTED_SESSION_TEXT,
  "sessions/index.json": IMPORTED_SESSION_INDEX,
};

/** 512KB + 1 字节：`MAX_MEMORY_BYTES` 的拒绝线。 */
const OVERSIZED_MEMORY = "x".repeat(512 * 1024 + 1);

const applyOne = (body) => ({ method: "POST", path: "/import/apply-one", body });
const applyAll = (body) => ({ method: "POST", path: "/import/apply", body });

/** 两侧都要跑的用例表。`tree` 是请求前的磁盘树，`expectHooks` 是 Rust 侧要断言的失效钩子帧。 */
const cases = [
  // ---- apply-one：mcp ----
  {
    name: "apply-one.mcp.imports",
    ...applyOne({ appId: "qoder", group: "mcp", name: "github" }),
    tree: qoderMcpTree,
    expectHooks: ["plugins_changed"],
  },
  {
    name: "apply-one.mcp.already-configured",
    ...applyOne({ appId: "qoder", group: "mcp", name: "github" }),
    tree: { ...qoderMcpTree, ".meowcode/mcp.json": meowTarget[".meowcode/mcp.json"] },
    expectHooks: [],
  },
  {
    name: "apply-one.mcp.not-in-plan",
    ...applyOne({ appId: "qoder", group: "mcp", name: "nope" }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply-one.mcp.keeps-existing-key-order",
    ...applyOne({ appId: "workbuddy", group: "mcp", name: "connector:ima" }),
    tree: {
      ...workbuddyTree,
      ".meowcode/mcp.json": JSON.stringify({ mcpServers: { zeta: { url: "https://z.example/mcp" }, alpha: { url: "https://a.example/mcp" } } }),
    },
    expectHooks: ["plugins_changed"],
  },

  // ---- apply-one：memory ----
  {
    name: "apply-one.memory.imports",
    ...applyOne({ appId: "qoder", group: "memory", name: "user-profile.md" }),
    tree: qoderMemoryTree,
    expectHooks: [],
  },
  {
    name: "apply-one.memory.appends-to-existing-index",
    ...applyOne({ appId: "qoder", group: "memory", name: "feedback-precision.md" }),
    tree: { ...qoderMemoryTree, ".meowcode/memory/MEMORY.md": "- [Existing](existing.md) — 已有条目" },
    expectHooks: [],
  },
  {
    name: "apply-one.memory.already-exists",
    ...applyOne({ appId: "qoder", group: "memory", name: "user-profile.md" }),
    tree: { ...qoderMemoryTree, ".meowcode/memory/user-profile.md": "已存在的同名记忆\n" },
    expectHooks: [],
  },
  {
    name: "apply-one.memory.too-large",
    ...applyOne({ appId: "qoder", group: "memory", name: "huge.md" }),
    tree: { ".qoder/memory/huge.md": OVERSIZED_MEMORY },
    expectHooks: [],
  },
  {
    name: "apply-one.memory.codex-rewrites-index-link",
    ...applyOne({ appId: "codex", group: "memory", name: "codex-raw_memories.md" }),
    tree: codexTree,
    expectHooks: [],
  },

  // ---- apply-one：skills ----
  {
    name: "apply-one.skills.imports",
    ...applyOne({ appId: "qoder", group: "skills", name: "present-skill" }),
    tree: qoderSkillTree,
    expectHooks: ["instructions_changed"],
  },
  {
    name: "apply-one.skills.already-exists",
    ...applyOne({ appId: "qoder", group: "skills", name: "present-skill" }),
    tree: { ...qoderSkillTree, ...meowSkillTarget },
    expectHooks: [],
  },
  {
    name: "apply-one.skills.workbuddy",
    ...applyOne({ appId: "workbuddy", group: "skills", name: "wb-skill" }),
    tree: workbuddyTree,
    expectHooks: ["instructions_changed"],
  },

  // ---- apply-one：tasks ----
  {
    name: "apply-one.tasks.qoder",
    ...applyOne({ appId: "qoder", group: "tasks", name: "实现 worktree", key: "qoder-chat:q-sess-1" }),
    tree: qoderTasksTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.qoder-matches-by-name",
    ...applyOne({ appId: "qoder", group: "tasks", name: "实现 worktree" }),
    tree: qoderTasksTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.qoder-source-cwd-exists",
    ...applyOne({ appId: "qoder", group: "tasks", name: "根目录会话", key: "qoder-chat:q-root-1" }),
    tree: { "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-cwd-root.sqlite") },
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.qoder-stub",
    ...applyOne({ appId: "qoder", group: "tasks", name: "没有正文的会话", key: "qoder-chat:q-empty-1" }),
    tree: { "AppData/Roaming/com.qodercn.app.stable/main.sqlite": file("qoder-empty.sqlite") },
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.codex",
    ...applyOne({ appId: "codex", group: "tasks", name: "隐藏PawnIO驱动微软商店安装入口", key: `codex:${uuidA}` }),
    tree: codexTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.codex-stub",
    ...applyOne({ appId: "codex", group: "tasks", name: `Codex session ${uuidB.slice(0, 8)}`, key: `codex:${uuidB}` }),
    tree: codexStubTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.zcode",
    ...applyOne({ appId: "zcode", group: "tasks", name: "调研汽水音乐歌单", key: "zcode-chat:sess_z1" }),
    tree: zcodeTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.opencode-v2",
    ...applyOne({ appId: "opencode", group: "tasks", name: "接入音乐歌单接口", key: "opencode-chat:ses_oc1" }),
    tree: opencodeTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.opencode-legacy",
    ...applyOne({ appId: "opencode", group: "tasks", name: "旧版 CLI 会话", key: "opencode-chat:ses_legacy1" }),
    tree: opencodeLegacyTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.workbuddy",
    ...applyOne({ appId: "workbuddy", group: "tasks", name: "实现 verify.ts", key: `workbuddy-chat:${uuidWb}` }),
    tree: workbuddyTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.dsh",
    ...applyOne({ appId: "dsh", group: "tasks", name: "修复主页打开文件夹失效", key: "dsh-chat:session-d1" }),
    tree: dshTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.dsh-stub",
    ...applyOne({ appId: "dsh", group: "tasks", name: "DSH session d2", key: "dsh-chat:session-d2" }),
    tree: dshStubTree,
    expectHooks: [],
  },
  {
    name: "apply-one.tasks.already-imported",
    ...applyOne({ appId: "qoder", group: "tasks", name: "实现 worktree", key: "qoder-chat:q-sess-1" }),
    tree: { ...qoderTasksTree, ...importedSessionTree },
    expectHooks: [],
  },

  // ---- apply-one：400 ----
  {
    name: "apply-one.400.app-id",
    ...applyOne({ appId: "nope", group: "mcp", name: "github" }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply-one.400.group",
    ...applyOne({ appId: "qoder", group: "nope", name: "github" }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply-one.400.name-missing",
    ...applyOne({ appId: "qoder", group: "mcp" }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply-one.400.name-empty",
    ...applyOne({ appId: "qoder", group: "mcp", name: "" }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply-one.400.name-not-a-string",
    ...applyOne({ appId: "qoder", group: "mcp", name: 5 }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply-one.400.null-body",
    ...applyOne("null"),
    tree: {},
    expectHooks: [],
  },
  {
    name: "apply-one.400.empty-body",
    ...applyOne(undefined),
    tree: {},
    expectHooks: [],
  },

  // ---- apply：整批 ----
  {
    name: "apply.all-groups",
    ...applyAll({ appId: "qoder", groups: ["mcp", "memory", "skills", "tasks"] }),
    tree: qoderAllTree,
    expectHooks: ["plugins_changed", "instructions_changed"],
  },
  {
    name: "apply.mcp-only",
    ...applyAll({ appId: "qoder", groups: ["mcp"] }),
    tree: qoderAllTree,
    expectHooks: ["plugins_changed"],
  },
  {
    name: "apply.memory-only",
    ...applyAll({ appId: "qoder", groups: ["memory"] }),
    tree: qoderAllTree,
    expectHooks: [],
  },
  {
    name: "apply.skills-only",
    ...applyAll({ appId: "qoder", groups: ["skills"] }),
    tree: qoderAllTree,
    expectHooks: ["instructions_changed"],
  },
  {
    name: "apply.tasks-only",
    ...applyAll({ appId: "qoder", groups: ["tasks"] }),
    tree: qoderAllTree,
    expectHooks: [],
  },
  {
    name: "apply.drops-unknown-groups",
    ...applyAll({ appId: "qoder", groups: ["mcp", "bogus", "memory"] }),
    tree: qoderAllTree,
    expectHooks: ["plugins_changed"],
  },
  {
    name: "apply.workbuddy-all",
    ...applyAll({ appId: "workbuddy", groups: ["mcp", "memory", "skills", "tasks"] }),
    tree: workbuddyTree,
    expectHooks: ["plugins_changed", "instructions_changed"],
  },
  {
    name: "apply.reports-failed-items",
    ...applyAll({ appId: "qoder", groups: ["memory"] }),
    tree: { ...qoderMemoryTree, ".qoder/memory/huge.md": OVERSIZED_MEMORY },
    expectHooks: [],
  },
  {
    name: "apply.repeat-is-all-skipped",
    ...applyAll({ appId: "qoder", groups: ["mcp", "memory", "skills", "tasks"] }),
    tree: {
      ...qoderAllTree,
      ...meowTarget,
      ".meowcode/memory/feedback-precision.md": "已存在的同名记忆\n",
      ...meowSkillTarget,
      ...importedSessionTree,
    },
    expectHooks: [],
  },
  {
    name: "apply.skills-already-installed",
    ...applyAll({ appId: "qoder", groups: ["skills"] }),
    tree: { ...qoderSkillTree, ".meowcode/skills/present-skill/SKILL.md": "已经在的技能\n" },
    expectHooks: [],
  },

  // ---- apply：400 ----
  {
    name: "apply.400.app-id",
    ...applyAll({ appId: "nope", groups: ["mcp"] }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply.400.groups-empty",
    ...applyAll({ appId: "qoder", groups: [] }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply.400.groups-missing",
    ...applyAll({ appId: "qoder" }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply.400.groups-all-unknown",
    ...applyAll({ appId: "qoder", groups: ["bogus"] }),
    tree: qoderMcpTree,
    expectHooks: [],
  },
  {
    name: "apply.400.null-body",
    ...applyAll("null"),
    tree: {},
    expectHooks: [],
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
    `wrote ${Object.keys(BINARIES).length} binaries and ${cases.length} import-write cases to meowcode-rs/fixtures/import-write`,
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
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    if (typeof content === "string") await writeFile(target, content, "utf8");
    else await writeFile(target, await readFile(path.join(binariesDir, content.file)));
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

/** 响应里万一带出绝对路径，统一换成占位符。 */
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

// ---- 文件树归一化（Node 与 Rust 两边是同一份规格） ----

/** `sessionFileName` 里 cwd 的净化规则：会话文件名带着临时目录名，两次运行必然不同。 */
function sanitizeCwd(cwd) {
  return cwd
    .replace(/^([a-zA-Z]):\\?/, "$1-")
    .replace(/[<>:"/\\|?*\s]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

/**
 * 会话文件里有一批**每次运行都不同**的值，比对前统一换成占位符：
 *  - `"id"` / `"parentId"`（只在 `sessions/` 下）：会话 uuid 与 16 位 entry id 是随机的，
 *    按首次出现顺序编号（跨文件共用一张表，所以 `index.json` 里的会话 id 必须和 `.jsonl`
 *    里的对得上）；
 *  - `"timestamp"` / `"addedAt"` / `"updatedAt"`：`new Date().toISOString()`；
 *  - `"mtimeMs"`：文件时间戳。
 * 根目录（`cwd` 里是 JSON 双反斜杠形式、文件名里是净化后的形式）统一换成 `<root>`。
 */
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
  out = out.replace(/"addedAt":"(?:[^"\\]|\\.)*"/g, '"addedAt":"<addedAt>"');
  out = out.replace(/"updatedAt":"(?:[^"\\]|\\.)*"/g, '"updatedAt":"<updatedAt>"');
  out = out.replace(/"mtimeMs":-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g, '"mtimeMs":<mtimeMs>');
  return out;
}

/** `index.json` 的 `files` 键序取决于 `Promise.all` 的完成顺序：按文件名重排后再比。 */
function sortIndexFiles(text) {
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    return text;
  }
  if (!parsed || typeof parsed !== "object" || !parsed.files || typeof parsed.files !== "object") {
    return text;
  }
  const files = {};
  for (const name of Object.keys(parsed.files).sort()) files[name] = parsed.files[name];
  return JSON.stringify({ ...parsed, files });
}

/** 只看 `<home>/.meowcode/**` 与会话目录里的 `*.jsonl` / `index.json`。 */
async function readTree(root, homeDir) {
  const out = {};
  const walk = async (dir, prefix) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const item of entries) {
      const relative = `${prefix}/${item.name}`;
      const full = path.join(dir, item.name);
      if (item.isDirectory()) {
        await walk(full, relative);
        continue;
      }
      out[relative] = await readFile(full, "utf8").catch(() => "");
    }
  };
  await walk(path.join(homeDir, ".meowcode"), ".meowcode");

  const sessionsDir = path.join(root, "sessions");
  let names = [];
  try {
    names = await readdir(sessionsDir);
  } catch {
    names = [];
  }
  for (const name of names) {
    if (!name.endsWith(".jsonl") && name !== "index.json") continue;
    const relative = `sessions/${name}`;
    const full = path.join(sessionsDir, name);
    let text = await readFile(full, "utf8").catch(() => "");
    if (name === "index.json") text = sortIndexFiles(text);
    out[relative] = text;
  }

  const idMap = new Map();
  const sanitized = sanitizeCwd(root);
  const sorted = Object.fromEntries(
    Object.entries(out)
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([relative, text]) => [
        relative.split(sanitized).join(ROOT_PLACEHOLDER),
        normalizeTreeText(text, root, idMap, relative.startsWith("sessions/")),
      ]),
  );
  return sorted;
}

async function record() {
  const table = JSON.parse(await readFile(path.join(fixturesDir, "cases.json"), "utf8"));
  const recordings = path.join(fixturesDir, "node");
  await rm(recordings, { recursive: true, force: true });
  await mkdir(recordings, { recursive: true });
  for (const testCase of table.cases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-import-write-"));
    try {
      await mkdir(path.join(root, "sessions"), { recursive: true });
      await materialize(root, testCase.tree ?? {});

      const server = startNodeServer(buildEnv(root, table.token, root));
      const baseUrl = await server.ready;

      const init = {
        method: testCase.method,
        headers: { authorization: `Bearer ${table.token}` },
      };
      if (testCase.body !== undefined) {
        init.headers["content-type"] = "application/json";
        // 字符串 body 原样发（`null` 这类非对象 body 要能发出去）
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
            tree: await readTree(root, root),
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
  console.log(
    `recorded ${table.cases.length} import-write cases from the Node server to meowcode-rs/fixtures/import-write/node`,
  );
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-import-write-contract.mjs <write|record>");
  process.exitCode = 1;
}
