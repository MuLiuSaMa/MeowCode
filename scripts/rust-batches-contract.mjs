#!/usr/bin/env node
/**
 * 七批「只有分支测试、没有 Node 录制对拍」路由的契约 fixtures（`meowcode-rs/fixtures/batches/`）。
 *
 *   node scripts/rust-batches-contract.mjs record   逐用例起真实 Node 服务端（`dist/server/server.js`），
 *                                                   把状态码、`content-type` / `cache-control`、响应体原文、
 *                                                   请求之后的文件树、出站模型请求体写进 `cases.json`
 *   node scripts/rust-batches-contract.mjs check    重新跑一遍并与 `cases.json` 逐字节比对
 *
 * 覆盖（对应 `docs/plan/rust-migration-gaps.md` §7 的七批）：
 *
 *   插件运行态   POST /plugins/disabled、POST /plugins/reload、POST /plugins/{id}/ui-error
 *   会话补漏     GET /session、POST /session/compact、POST /session/checkpoints/restore
 *   侧栏写侧     /side/session/{new,prompt,abort,compact,steer,queue/*,model,mode,permissions,
 *                recovered/discard,context,messages} 与 /side/approval/response 里可独立复现的部分
 *   诊断         GET /diagnostics/{summary,traces,prompt}（无回合空态 + limit 夹取）
 *   辅助模型     POST /session/suggestion、POST /prompt/polish、POST /learning/consolidate
 *                （桩 provider 起在回环端口，逐字节录出站请求体）
 *   一键审查     POST /review/start 的三条判定与 reviewer prompt 组装
 *   插件创作     /session/tools 里三件套的最终定义 + `createExtensionHost` 落盘文件树
 *
 * 每个用例：
 *  - 全新 Node 进程 + 全新临时树；`tree` 是启动前的磁盘树，`mainSession` / `sideSession`
 *    预置会话文件（可分别通过 `state.json` 的 `lastSessionFile` / `sideLastSessionFile` 激活）；
 *  - `requests` 是按序打给同一个服务端的请求，`expect.responses` 与之逐项对应；
 *  - `stub` 起一个 OpenAI 兼容的桩 provider：请求体逐字节录进 `expect.outbound`（只比 body），
 *    回包由 `stub.replies` 里的 SSE 原文决定 —— Rust 重放时用同一个桩、同一串回包；
 *  - 写路由比**全部请求之后**的文件树；Node 启动日志目录（`logs/`）与 `.git/` 不参与；
 *  - 比 `<root>` 占位符归一化后的原文。另有几类不稳定值按占位符比对：
 *    `<uuid>`（randomUUID）、`<id>`（会话条目 id 的 16 位十六进制 / 学习日志 8 位）、
 *    `<iso>`（ISO 时间戳）、`<date>`（ISO 日期）、`<sessionFile>`（会话文件名里的时间戳 +
 *    临时根派生名）、`<stub>`（桩 provider 的回环端口）。
 *
 * 已知不能逐字节比对、只录原文供参考的字段（用例里显式标 `ignoreBodyFields` / `compareBody:false`）：
 *  - `/diagnostics/prompt` 的 `promptVersion`：Node 在会话恢复时就地算哈希，Rust 只在回合里写入；
 *  - `/side/session/context`：Rust 侧指令装配 / 技能 token 没迁（见 `routes_side_runtime` 文档）；
 *  - `/review/start` 的出站请求体：reviewer 子 Agent 的系统提示词由 task 运行时装配，只比
 *    组装好的 user prompt（`expect.reviewPrompt`）。
 *
 * 插件创作三件套不是 HTTP 路由：定义从真服务端 `GET /session/tools` 取（Node 把 builtin 插件
 * 工厂注册进动态工具表后的最终形态），执行侧直接调用 `dist/server/extensions.js` 的
 * `createExtensionHost` 与 `dist/plugins/builtin/extension-authoring/index.js` 的工厂
 * （与 Node 服务端同一份 dist 产物）。
 */
import { fork } from "node:child_process";
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "batches");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");
const builtinPluginsDir = path.join(repoRoot, "dist", "plugins", "builtin");

const TOKEN = "batches-contract-token";
const ROOT_PLACEHOLDER = "<root>";

// ---------------------------------------------------------------------------
// 桩 provider：OpenAI 兼容 SSE，回包由用例脚本给定，请求体逐字节录下
// ---------------------------------------------------------------------------

function sseReply(content, finish = "stop") {
  const chunk = (delta, finishReason = null, usage) =>
    `data: ${JSON.stringify({
      id: "chatcmpl-batches",
      object: "chat.completion.chunk",
      created: 1,
      model: "stub-model",
      choices: [{ index: 0, delta, finish_reason: finishReason }],
      ...(usage ? { usage } : {}),
    })}\n\n`;
  return [
    chunk({ role: "assistant", content }),
    chunk({}, finish),
    chunk({}, null, { prompt_tokens: 10, completion_tokens: 4, total_tokens: 14 }),
    "data: [DONE]\n\n",
  ].join("");
}

function startStubProvider(replies) {
  const captured = [];
  const server = http.createServer((request, response) => {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      captured.push({ path: request.url ?? "", body });
      const index = Math.min(captured.length - 1, replies.length - 1);
      response.writeHead(200, {
        "content-type": "text/event-stream",
        "cache-control": "no-cache",
        connection: "close",
      });
      response.end(replies[index] ?? sseReply("ok"));
    });
  });
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      resolve({
        url: `http://127.0.0.1:${server.address().port}/v1`,
        captured,
        close: () => server.close(),
      });
    });
  });
}

// ---------------------------------------------------------------------------
// 环境 / 服务器
// ---------------------------------------------------------------------------

function buildEnv(root, extra = {}) {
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
    MEOWCODE_SERVER_TOKEN: TOKEN,
    MEOWCODE_SESSIONS_DIR: path.join(root, "sessions"),
    MEOWCODE_WORKTREES_DIR: path.join(root, "worktrees"),
    MEOWCODE_WORKSPACE: path.join(root, "workspace"),
    // 默认不加载 dist 里的内置插件：插件运行态用例只比我们自己放的桩插件。
    MEOWCODE_BUILTIN_PLUGINS_DIR: path.join(root, "builtin-plugins"),
    MEOWCODE_PROVIDER_ID: "",
    MEOWCODE_PROVIDERS: "[]",
    MEOWCODE_PROVIDER_PREFS: "{}",
    MEOWCODE_MARKETPLACE_DIR: path.join(root, "marketplace"),
    MEOWCODE_PLUGINS: JSON.stringify({ disabled: [] }),
    MEOWCODE_SELF_LEARNING: "0",
    MEOWCODE_MEMORY: "1",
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
  return { child, ready, exited, stderr: () => stderr };
}

// ---------------------------------------------------------------------------
// 会话 fixture
// ---------------------------------------------------------------------------

const SESSION_HEADER = {
  type: "session",
  version: 1,
  id: "contract-session",
  createdAt: "2026-01-01T00:00:00.000Z",
};

function withHeader(header, entries) {
  return [{ ...header, cwd: `${ROOT_PLACEHOLDER}/workspace` }, ...entries];
}

/** 干净的会话：没有 queued_prompt，`GET /session` 的恢复语义两边一致。 */
const SESSION_ENTRIES = withHeader(SESSION_HEADER, [
  {
    type: "message",
    id: "m1",
    parentId: "contract-session",
    timestamp: "2026-01-01T00:00:01.000Z",
    message: { role: "user", content: "先看计划" },
  },
  {
    type: "message",
    id: "m2",
    parentId: "m1",
    timestamp: "2026-01-01T00:00:02.000Z",
    message: { role: "assistant", content: "好，我先跑测试。" },
  },
  {
    type: "title",
    id: "t1",
    parentId: "m2",
    timestamp: "2026-01-01T00:00:03.000Z",
    title: "演示会话",
  },
  {
    type: "usage",
    roundId: "r1",
    inputTokens: 100,
    uncachedInputTokens: 60,
    outputTokens: 20,
    cacheReadTokens: 40,
    cacheWriteTokens: 5,
    source: "chat",
  },
  {
    type: "usage",
    roundId: "r1",
    inputTokens: 150,
    uncachedInputTokens: 90,
    outputTokens: 30,
    cacheReadTokens: 60,
    source: "chat",
  },
  {
    type: "usage",
    roundId: "r2",
    inputTokens: 999,
    outputTokens: 999,
    source: "suggestion",
  },
  {
    type: "metrics",
    tokensPerSecond: 12.5,
    responseMs: 340,
    firstTokenMs: 120,
  },
  {
    type: "plan",
    id: "p1",
    parentId: "t1",
    timestamp: "2026-01-01T00:00:04.000Z",
    steps: [
      { title: "第一步", status: "completed" },
      { title: "第二步", status: "in_progress" },
    ],
    explanation: "换了实现顺序",
  },
  {
    type: "session_settings",
    approvalMode: "ask",
    mode: "goal",
    agentProfile: "minimal",
    harnessArchitecture: "custom-x",
  },
  {
    type: "subagent",
    agentId: "agent-1",
    callId: "call-1",
    description: "子任务",
    agentType: "reviewer",
    background: true,
    status: "running",
    startedAt: "2026-01-01T00:00:05.000Z",
    usage: { inputTokens: 5, outputTokens: 2 },
  },
]);

const SIDE_SESSION_ENTRIES = withHeader(
  { ...SESSION_HEADER, id: "side-session" },
  [
    {
      type: "message",
      id: "sm1",
      parentId: "side-session",
      timestamp: "2026-01-01T00:00:01.000Z",
      message: { role: "user", content: "侧边问一句" },
    },
    {
      type: "message",
      id: "sm2",
      parentId: "sm1",
      timestamp: "2026-01-01T00:00:02.000Z",
      message: { role: "assistant", content: "侧边答一句" },
    },
    {
      type: "session_settings",
      approvalMode: "read-only",
      mode: "default",
    },
  ],
);

const SIDE_RECOVERED_ENTRIES = withHeader(
  { ...SESSION_HEADER, id: "side-recovered" },
  [
    {
      type: "message",
      id: "rm1",
      parentId: "side-recovered",
      timestamp: "2026-01-01T00:00:01.000Z",
      message: { role: "user", content: "还在排队" },
    },
    {
      type: "queued_prompt",
      id: "qp1",
      parentId: "rm1",
      timestamp: "2026-01-01T00:00:02.000Z",
      queueId: "q-recovered",
      text: "排队中的问题",
    },
  ],
);

/** 压缩用会话：两条 message 之后没有 compaction 条目。 */
const COMPACT_ENTRIES = withHeader(SESSION_HEADER, [
  {
    type: "message",
    id: "m1",
    parentId: "contract-session",
    timestamp: "2026-01-01T00:00:01.000Z",
    message: { role: "user", content: "把上下文压一下" },
  },
  {
    type: "message",
    id: "m2",
    parentId: "m1",
    timestamp: "2026-01-01T00:00:02.000Z",
    message: { role: "assistant", content: "好。" },
  },
]);

/** restore 用会话：检查点之前有完整的 turn / 消息 / 检查点 / 标题。 */
const RESTORE_ENTRIES = withHeader({ ...SESSION_HEADER, version: 2 }, [
  {
    type: "turn_start",
    id: "ts1",
    parentId: "contract-session",
    timestamp: "2026-01-01T00:00:01.000Z",
    turnId: "turn-1",
  },
  {
    type: "message",
    id: "m1",
    parentId: "ts1",
    timestamp: "2026-01-01T00:00:02.000Z",
    message: { role: "user", content: "第一步" },
  },
  {
    type: "checkpoint",
    id: "c1",
    parentId: "m1",
    timestamp: "2026-01-01T00:00:03.000Z",
    label: "before-edit",
    auto: false,
    turnId: "turn-1",
    fileChanges: ["src/a.ts"],
  },
  {
    type: "message",
    id: "m2",
    parentId: "c1",
    timestamp: "2026-01-01T00:00:04.000Z",
    message: { role: "assistant", content: "做完了" },
  },
  {
    type: "turn_end",
    id: "te1",
    parentId: "m2",
    timestamp: "2026-01-01T00:00:05.000Z",
    turnId: "turn-1",
    status: "completed",
  },
  {
    type: "checkpoint",
    id: "c2",
    parentId: "te1",
    timestamp: "2026-01-01T00:00:06.000Z",
    label: "before-second",
    auto: true,
    fileChanges: [],
    snapshot: { count: 1, bytes: 64 },
  },
  {
    type: "message",
    id: "m3",
    parentId: "c2",
    timestamp: "2026-01-01T00:00:07.000Z",
    message: { role: "user", content: "第二步" },
  },
  {
    type: "title",
    id: "t1",
    parentId: "m3",
    timestamp: "2026-01-01T00:00:08.000Z",
    title: "演示会话",
  },
]);

/** 学习整理用会话：有 user / assistant 往返，transcript 非空。 */
const LEARNING_ENTRIES = withHeader(SESSION_HEADER, [
  {
    type: "message",
    id: "m1",
    parentId: "contract-session",
    timestamp: "2026-01-01T00:00:01.000Z",
    message: { role: "user", content: "以后提交前先跑契约测试。" },
  },
  {
    type: "message",
    id: "m2",
    parentId: "m1",
    timestamp: "2026-01-01T00:00:02.000Z",
    message: { role: "assistant", content: "记住了，提交前会先跑。" },
  },
]);

const PLUGIN_MANIFEST = (id, name, version, permissions) =>
  `${JSON.stringify(
    { id, name, version, apiVersion: 2, main: "index.ts", permissions },
    null,
    2,
  )}\n`;

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

const cases = [];

function caseOf(definition) {
  cases.push(definition);
  return definition;
}

// ---- 插件运行态 -----------------------------------------------------------

const STUB_PLUGINS_TREE = {
  "workspace/.meowcode/plugins/alpha-plugin/plugin.json": PLUGIN_MANIFEST(
    "alpha-plugin",
    "阿尔法插件",
    "1.2.3",
    ["tools", "commands"],
  ),
  "workspace/.meowcode/plugins/alpha-plugin/index.ts":
    "// @meowcode name: 阿尔法插件\n// @meowcode description: 项目层桩插件\nexport default () => {};\n",
  ".meowcode/plugins/beta-plugin/plugin.json": PLUGIN_MANIFEST(
    "beta-plugin",
    "贝塔插件",
    "0.0.9",
    ["hooks"],
  ),
  ".meowcode/plugins/beta-plugin/index.ts":
    "// @meowcode name: 贝塔插件\n// @meowcode description: 用户层桩插件\nexport default () => {};\n",
  "workspace/.meowcode/commands/hello.md":
    "---\ndescription: 打个招呼\n---\n\nSay hello.\n",
};

caseOf({
  name: "plugins.reload.empty-tree",
  requests: [{ method: "POST", path: "/plugins/reload", body: {} }],
  compareEvents: true,
  tree: {},
});

caseOf({
  name: "plugins.reload.with-commands",
  requests: [{ method: "POST", path: "/plugins/reload", body: {} }],
  compareEvents: true,
  tree: STUB_PLUGINS_TREE,
});

caseOf({
  name: "plugins.disabled.empty-tree",
  requests: [{ method: "POST", path: "/plugins/disabled", body: { disabled: [] } }],
  compareEvents: true,
  tree: { "workspace/keep.txt": "x" },
});

caseOf({
  name: "plugins.disabled.stub-plugins",
  requests: [{ method: "POST", path: "/plugins/disabled", body: { disabled: [] } }],
  compareEvents: true,
  tree: STUB_PLUGINS_TREE,
});

caseOf({
  name: "plugins.disabled.filters-and-disables",
  requests: [
    {
      method: "POST",
      path: "/plugins/disabled",
      body: { disabled: ["alpha-plugin", 42, "", "   ", null, "beta-plugin"] },
    },
  ],
  compareEvents: true,
  tree: STUB_PLUGINS_TREE,
});

caseOf({
  name: "plugins.disabled.invalid-body",
  requests: [
    { method: "POST", path: "/plugins/disabled", body: {} },
    { method: "POST", path: "/plugins/disabled", body: { disabled: "nope" } },
    { method: "POST", path: "/plugins/disabled", rawBody: "{not json" },
    { method: "GET", path: "/plugins/disabled" },
  ],
  tree: {},
});

caseOf({
  name: "plugins.ui-error.records",
  requests: [
    { method: "POST", path: "/plugins/alpha-plugin/ui-error", body: { message: "渲染失败", slot: "panel" } },
    { method: "POST", path: "/plugins/unknown/ui-error", body: { message: "" } },
    { method: "POST", path: "/plugins/alpha-plugin/ui-error", rawBody: "{not json" },
    { method: "GET", path: "/plugins/alpha-plugin/ui-error" },
  ],
  tree: STUB_PLUGINS_TREE,
});

// ---- GET /session ---------------------------------------------------------

caseOf({
  name: "session.get.no-session",
  requests: [
    { method: "GET", path: "/session" },
    { method: "POST", path: "/session", body: {} },
  ],
  tree: {},
});

caseOf({
  name: "session.get.restored",
  mainSession: { file: "s1.jsonl", entries: SESSION_ENTRIES, active: true },
  requests: [{ method: "GET", path: "/session" }],
  tree: {},
});

caseOf({
  name: "session.get.header-only",
  mainSession: {
    file: "s1.jsonl",
    entries: withHeader(SESSION_HEADER, []),
    active: true,
  },
  requests: [{ method: "GET", path: "/session" }],
  tree: {},
});

// ---- POST /session/compact ------------------------------------------------

caseOf({
  name: "session.compact.no-session",
  requests: [{ method: "POST", path: "/session/compact", body: {} }],
  tree: {},
});

caseOf({
  name: "session.compact.nothing-to-compact",
  mainSession: {
    file: "s1.jsonl",
    entries: withHeader(SESSION_HEADER, [
      {
        type: "message",
        id: "m1",
        parentId: "contract-session",
        timestamp: "2026-01-01T00:00:01.000Z",
        message: { role: "user", content: "已经压过了" },
      },
      {
        type: "compaction_summary",
        id: "cs1",
        parentId: "m1",
        timestamp: "2026-01-01T00:00:02.000Z",
        summary: "早先的摘要",
      },
    ]),
    active: true,
  },
  requests: [{ method: "POST", path: "/session/compact", body: {} }],
  tree: {},
});

caseOf({
  name: "session.compact.success",
  mainSession: { file: "s1.jsonl", entries: COMPACT_ENTRIES, active: true },
  stub: { replies: [sseReply("上下文摘要：用户要求压缩历史。")] },
  providers: true,
  requests: [{ method: "POST", path: "/session/compact", body: {} }],
  tree: {},
});

// ---- POST /session/checkpoints/restore ------------------------------------

caseOf({
  name: "session.restore.missing-checkpoint-id",
  mainSession: { file: "s1.jsonl", entries: RESTORE_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/session/checkpoints/restore", body: {} },
    { method: "POST", path: "/session/checkpoints/restore", body: { checkpointId: "   " } },
  ],
  tree: {},
});

caseOf({
  name: "session.restore.no-session",
  requests: [{ method: "POST", path: "/session/checkpoints/restore", body: { checkpointId: "c1" } }],
  tree: {},
});

caseOf({
  name: "session.restore.unknown-checkpoint",
  mainSession: { file: "s1.jsonl", entries: RESTORE_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/session/checkpoints/restore", body: { checkpointId: "nope" } },
  ],
  tree: {},
});

caseOf({
  name: "session.restore.success",
  mainSession: { file: "s1.jsonl", entries: RESTORE_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/session/checkpoints/restore", body: { checkpointId: "c2" } },
  ],
  tree: {},
});

caseOf({
  name: "session.restore.preserve-checkpoints",
  mainSession: { file: "s1.jsonl", entries: RESTORE_ENTRIES, active: true },
  requests: [
    {
      method: "POST",
      path: "/session/checkpoints/restore",
      body: { checkpointId: "c2", preserveCheckpoints: true },
    },
  ],
  tree: {},
});

// ---- 诊断 -----------------------------------------------------------------

caseOf({
  name: "diagnostics.summary.empty",
  requests: [{ method: "GET", path: "/diagnostics/summary" }],
  tree: {},
});

caseOf({
  name: "diagnostics.summary.with-session",
  mainSession: { file: "s1.jsonl", entries: SESSION_ENTRIES, active: true },
  requests: [{ method: "GET", path: "/diagnostics/summary" }],
  tree: {},
});

caseOf({
  name: "diagnostics.traces.limit-clamping",
  mainSession: { file: "s1.jsonl", entries: SESSION_ENTRIES, active: true },
  requests: [
    { method: "GET", path: "/diagnostics/traces" },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "0" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "-5" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "1e9" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "2.9" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "abc" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "Infinity" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "0x10" } },
    { method: "GET", path: "/diagnostics/traces", query: { limit: "500", session: "unknown" } },
  ],
  tree: {},
});

caseOf({
  name: "diagnostics.prompt.limit-clamping",
  mainSession: { file: "s1.jsonl", entries: SESSION_ENTRIES, active: true },
  requests: [
    { method: "GET", path: "/diagnostics/prompt" },
    { method: "GET", path: "/diagnostics/prompt", query: { limit: "0" } },
    { method: "GET", path: "/diagnostics/prompt", query: { limit: "999" } },
    { method: "GET", path: "/diagnostics/prompt", query: { limit: "abc" } },
    { method: "GET", path: "/diagnostics/prompt", query: { limit: "-1" } },
  ],
  ignoreBodyFields: ["promptVersion"],
  tree: {},
});

caseOf({
  name: "diagnostics.methods-are-404",
  requests: [
    { method: "POST", path: "/diagnostics/summary", body: {} },
    { method: "POST", path: "/diagnostics/traces", body: {} },
    { method: "POST", path: "/diagnostics/prompt", body: {} },
  ],
  tree: {},
});

// ---- 侧栏读面 / 写侧 -------------------------------------------------------

caseOf({
  name: "side.get.none",
  requests: [
    { method: "GET", path: "/side/session" },
    { method: "GET", path: "/side/session/messages" },
  ],
  tree: {},
});

caseOf({
  name: "side.get.restored",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "GET", path: "/side/session" },
    { method: "GET", path: "/side/session/messages" },
    { method: "GET", path: "/side/session/permissions" },
  ],
  tree: {},
});

caseOf({
  name: "side.new.creates-session",
  providers: true,
  requests: [{ method: "POST", path: "/side/session/new", body: { cwd: `${ROOT_PLACEHOLDER}/workspace` } }],
  tree: {},
});

caseOf({
  name: "side.queue-errors",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/side/session/queue/remove", body: {} },
    { method: "POST", path: "/side/session/queue/remove", body: { id: "  " } },
    { method: "POST", path: "/side/session/queue/remove", body: { id: "q-unknown" } },
    { method: "POST", path: "/side/session/queue/reorder", body: { id: "q-unknown" } },
    {
      method: "POST",
      path: "/side/session/queue/reorder",
      body: { id: "q-unknown", beforeId: "  " },
    },
    { method: "POST", path: "/side/session/queue/edit", body: { id: "q-unknown" } },
    {
      method: "POST",
      path: "/side/session/queue/edit",
      body: { id: "q-unknown", message: "  " },
    },
    { method: "POST", path: "/side/session/steer", body: { id: "q-unknown" } },
  ],
  tree: {},
});

caseOf({
  name: "side.recovered.discard",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_RECOVERED_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/side/session/recovered/discard", body: {} },
    { method: "POST", path: "/side/session/recovered/discard", body: { id: " " } },
    { method: "POST", path: "/side/session/recovered/discard", body: { id: "q-missing" } },
  ],
  tree: {},
});

caseOf({
  name: "side.recovered.discard.success",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_RECOVERED_ENTRIES, active: true },
  requests: [
    {
      method: "POST",
      path: "/side/session/recovered/discard",
      body: { id: "q-recovered" },
    },
  ],
  tree: {},
});

caseOf({
  name: "side.abort-and-approval",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/side/session/abort", body: {} },
    { method: "POST", path: "/side/approval/response", body: { callId: "call-unknown", approved: true } },
    { method: "POST", path: "/side/approval/response", body: { callId: "call-unknown", approved: false } },
    { method: "POST", path: "/side/approval/response", body: {} },
  ],
  tree: {},
});

caseOf({
  name: "side.prompt.errors",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "POST", path: "/side/session/prompt", body: {} },
    { method: "POST", path: "/side/session/prompt", body: { message: "   " } },
    { method: "POST", path: "/side/session/prompt", body: { message: "hi", queueId: "" } },
    {
      method: "POST",
      path: "/side/session/prompt",
      body: { message: "hi", queueId: "x".repeat(101) },
    },
  ],
  tree: {},
});

caseOf({
  name: "side.prompt.no-session",
  requests: [{ method: "POST", path: "/side/session/prompt", body: { message: "hi" } }],
  tree: {},
});

caseOf({
  name: "side.permissions.put",
  providers: true,
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "PUT", path: "/side/session/permissions", body: { mode: "default" } },
    { method: "PUT", path: "/side/session/permissions", body: { mode: "full" } },
    { method: "PUT", path: "/side/session/permissions", body: { mode: "nope" } },
  ],
  tree: {},
});

caseOf({
  name: "side.permissions.put.no-provider",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [{ method: "PUT", path: "/side/session/permissions", body: { mode: "ask" } }],
  tree: {},
});

caseOf({
  name: "side.mode.put",
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "PUT", path: "/side/session/mode", body: { mode: "nope" } },
    { method: "PUT", path: "/side/session/mode", body: { mode: "plan" } },
    { method: "PUT", path: "/side/session/mode", body: { mode: "goal" } },
    { method: "PUT", path: "/side/session/mode", body: { mode: "default" } },
  ],
  compareEvents: true,
  tree: {},
});

caseOf({
  name: "side.model.put",
  providers: true,
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [
    { method: "PUT", path: "/side/session/model", body: { provider: "missing", modelId: "x" } },
    { method: "PUT", path: "/side/session/model", body: { provider: "stub", modelId: "stub-model" } },
    { method: "PUT", path: "/side/session/model", body: { provider: "stub" } },
    {
      method: "PUT",
      path: "/side/session/model",
      body: { provider: "stub", reasoningEffort: "high" },
    },
  ],
  tree: {},
});

caseOf({
  name: "side.context",
  providers: true,
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  requests: [{ method: "GET", path: "/side/session/context" }],
  compareBody: false,
  tree: {},
});

caseOf({
  name: "side.compact.no-session",
  requests: [{ method: "POST", path: "/side/session/compact", body: {} }],
  tree: {},
});

caseOf({
  name: "side.compact.nothing-to-compact",
  sideSession: {
    file: "side/side1.jsonl",
    entries: withHeader({ ...SESSION_HEADER, id: "side-session" }, []),
    active: true,
  },
  requests: [{ method: "POST", path: "/side/session/compact", body: {} }],
  tree: {},
});

caseOf({
  name: "side.compact.success",
  providers: true,
  sideSession: { file: "side/side1.jsonl", entries: SIDE_SESSION_ENTRIES, active: true },
  stub: { replies: [sseReply("侧边会话的压缩摘要。")] },
  requests: [{ method: "POST", path: "/side/session/compact", body: {} }],
  tree: {},
});

// ---- 辅助模型：suggestion / polish / consolidate ---------------------------

caseOf({
  name: "suggestion.request-errors",
  requests: [
    { method: "POST", path: "/session/suggestion", body: {} },
    { method: "POST", path: "/session/suggestion", body: { sessionId: "  " } },
    { method: "POST", path: "/session/suggestion", body: { sessionId: 42 } },
    { method: "POST", path: "/session/suggestion", body: { sessionId: "missing-session" } },
  ],
  tree: {},
});

caseOf({
  name: "suggestion.no-assistant-message",
  mainSession: {
    file: "s1.jsonl",
    entries: withHeader(SESSION_HEADER, []),
    active: true,
  },
  providers: true,
  requests: [{ method: "POST", path: "/session/suggestion", body: { sessionId: "contract-session" } }],
  tree: {},
});

caseOf({
  name: "suggestion.plan-mode",
  mainSession: {
    file: "s1.jsonl",
    entries: withHeader(SESSION_HEADER, [
      {
        type: "message",
        id: "m1",
        parentId: "contract-session",
        timestamp: "2026-01-01T00:00:01.000Z",
        message: { role: "assistant", content: "计划已写好。" },
      },
      { type: "session_settings", mode: "plan" },
    ]),
    active: true,
  },
  providers: true,
  requests: [{ method: "POST", path: "/session/suggestion", body: { sessionId: "contract-session" } }],
  tree: {},
});

caseOf({
  name: "suggestion.success",
  mainSession: { file: "s1.jsonl", entries: SESSION_ENTRIES, active: true },
  providers: true,
  stub: { replies: [sseReply("Run the tests again.")] },
  requests: [{ method: "POST", path: "/session/suggestion", body: { sessionId: "contract-session" } }],
  tree: {},
});

caseOf({
  name: "polish.request-errors",
  providers: true,
  requests: [
    { method: "POST", path: "/prompt/polish", body: {} },
    { method: "POST", path: "/prompt/polish", body: { text: "   " } },
    { method: "POST", path: "/prompt/polish", body: { text: "x".repeat(8_001) } },
    { method: "POST", path: "/prompt/polish", body: { text: "hi", side: "yes" } },
  ],
  tree: {},
});

caseOf({
  name: "polish.success",
  providers: true,
  stub: { replies: [sseReply("Please fix the login flow, keeping the API unchanged.")] },
  requests: [{ method: "POST", path: "/prompt/polish", body: { text: "修复登录，接口别动" } }],
  tree: {},
});

caseOf({
  name: "polish.side-runtime",
  providers: true,
  stub: { replies: [sseReply("Rewrite the draft prompt.")] },
  requests: [{ method: "POST", path: "/prompt/polish", body: { text: "美化一下", side: true } }],
  tree: {},
});

caseOf({
  name: "consolidate.disabled",
  mainSession: { file: "s1.jsonl", entries: LEARNING_ENTRIES, active: true },
  requests: [{ method: "POST", path: "/learning/consolidate", body: {} }],
  tree: {},
});

caseOf({
  name: "consolidate.success",
  mainSession: { file: "s1.jsonl", entries: LEARNING_ENTRIES, active: true },
  env: { MEOWCODE_SELF_LEARNING: "1" },
  providers: true,
  stub: {
    replies: [
      sseReply(
        '{"ops":[{"op":"guideline","scope":"project","text":"提交前先跑契约测试。","trigger":{"keyword":"提交"},"reason":"会话里反复出现"}]}',
      ),
    ],
  },
  requests: [{ method: "POST", path: "/learning/consolidate", body: {} }],
  tree: {},
});

// ---- 一键审查 --------------------------------------------------------------

caseOf({
  name: "review.no-session",
  requests: [{ method: "POST", path: "/review/start", body: {} }],
  tree: {},
});

caseOf({
  name: "review.not-a-repo",
  mainSession: {
    file: "s1.jsonl",
    entries: withHeader(SESSION_HEADER, []),
    active: true,
  },
  requests: [{ method: "POST", path: "/review/start", body: {} }],
  tree: { "workspace/file.txt": "plain\n" },
});

const GIT_BASE_FILES = {
  "workspace/src/a.ts": "export const a = 1;\n",
  "workspace/src/b.ts": "export const b = 2;\n",
  "workspace/README.md": "# demo\n",
};

caseOf({
  name: "review.no-changes",
  mainSession: { file: "s1.jsonl", entries: withHeader(SESSION_HEADER, []), active: true },
  gitSetup: {
    files: GIT_BASE_FILES,
    steps: ["init", "add-all", "commit"],
  },
  requests: [{ method: "POST", path: "/review/start", body: {} }],
  tree: {},
});

caseOf({
  name: "review.success-prompt-assembly",
  mainSession: { file: "s1.jsonl", entries: withHeader(SESSION_HEADER, []), active: true },
  gitSetup: {
    files: GIT_BASE_FILES,
    steps: [
      "init",
      "add-all",
      "commit",
      { write: "workspace/src/a.ts", content: "export const a = 42;\nexport const b = 2;\n" },
      { write: "workspace/src/new.ts", content: "export const added = true;\n" },
      { write: "workspace/README.md", content: "# demo\n\nstaged line\n" },
      { git: ["add", "README.md"] },
    ],
  },
  providers: true,
  stub: { replies: [sseReply("No blocking issues found.")] },
  requests: [{ method: "POST", path: "/review/start", body: {} }],
  reviewPrompt: true,
  compareBody: false,
  // 子 Agent 回合的 `durationMs` 是墙钟，Rust 侧的派发实现也不同（tree 只留原文参考）。
  compareTree: false,
  tree: {},
});

// ---------------------------------------------------------------------------
// 材料化 / 归一化 / 读树
// ---------------------------------------------------------------------------

async function materializeTree(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content, "utf8");
  }
}

async function materializeSession(root, session, activeKey) {
  const sessionsDir = path.join(root, "sessions");
  const file = path.join(sessionsDir, session.file);
  await mkdir(path.dirname(file), { recursive: true });
  const lines = session.entries.map((entry) => {
    if (entry.type === "session" && entry.cwd === undefined) {
      return JSON.stringify({ ...entry, cwd: path.join(root, "workspace") });
    }
    if (typeof entry.cwd === "string") {
      return JSON.stringify({ ...entry, cwd: entry.cwd.split(ROOT_PLACEHOLDER).join(root) });
    }
    return JSON.stringify(entry);
  });
  await writeFile(file, `${lines.join("\n")}\n`, "utf8");
  return { file, active: session.active === true };
}

async function writeState(root, main, side) {
  const state = { version: 1 };
  if (main?.active) state.lastSessionFile = main.file;
  if (side?.active) state.sideLastSessionFile = side.file;
  if (Object.keys(state).length === 1) return;
  state.updatedAt = "2026-01-01T00:00:00.000Z";
  const sessionsDir = path.join(root, "sessions");
  await mkdir(sessionsDir, { recursive: true });
  await writeFile(path.join(sessionsDir, "state.json"), JSON.stringify(state), "utf8");
}

function git(root, args) {
  return execFileSync("git", args, {
    cwd: root,
    encoding: "utf8",
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: "MeowCode",
      GIT_AUTHOR_EMAIL: "contract@meowcode.invalid",
      GIT_COMMITTER_NAME: "MeowCode",
      GIT_COMMITTER_EMAIL: "contract@meowcode.invalid",
      GIT_AUTHOR_DATE: "2026-01-01T00:00:00Z",
      GIT_COMMITTER_DATE: "2026-01-01T00:00:00Z",
      GIT_CONFIG_NOSYSTEM: "1",
    },
  });
}

async function materializeGit(root, setup) {
  if (!setup) return;
  await materializeTree(root, setup.files);
  const repo = path.join(root, "workspace");
  for (const step of setup.steps) {
    if (step === "init") git(repo, ["init", "-q", "-b", "main"]);
    else if (step === "add-all") git(repo, ["add", "-A"]);
    else if (step === "commit") git(repo, ["commit", "-q", "-m", "init"]);
    else if (step.write) {
      const file = path.join(root, step.write);
      await mkdir(path.dirname(file), { recursive: true });
      await writeFile(file, step.content, "utf8");
    } else if (step.git) git(repo, step.git);
  }
}

const IGNORED_TREE = [
  /^logs\//,
  /\/\.git\//,
  /^\.git\//,
  /\/tool-output\//,
  /^sessions\/assets\//,
  // Node 的会话列表缓存：`mtimeMs` 每次启动都不同，Rust 侧不写这份缓存。
  /^sessions\/(?:.*\/)?index\.json$/,
];

async function readTree(root, placeholder) {
  const out = {};
  const walk = async (dir, prefix) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
      if (IGNORED_TREE.some((pattern) => pattern.test(relative))) continue;
      const absolute = path.join(dir, entry.name);
      let info;
      try {
        info = await stat(absolute);
      } catch {
        continue;
      }
      if (info.isDirectory()) await walk(absolute, relative);
      else {
        const content = await readFile(absolute);
        out[relative] = content.includes(0)
          ? `<binary ${content.length} bytes>`
          : content.toString("utf8");
      }
    }
  };
  await walk(root, "");
  const normalized = {};
  for (const [key, value] of Object.entries(out)) {
    let content = value;
    // 辅助调用的用量落账 Rust 侧未接（`routes_model_ops` 模块文档「usage 落账」）：
    // 两侧 `.jsonl` 里的 `usage` 行整行剔除后再比树。
    if (key.endsWith(".jsonl")) {
      content = content
        .split("\n")
        .filter((line) => !line.startsWith('{"type":"usage"'))
        .join("\n");
    }
    normalized[normalizeText(key, root, placeholder)] = normalizeText(content, root, placeholder);
  }
  return normalized;
}

function escapeReplace(text, needle, replacement) {
  return text.split(needle).join(replacement);
}

function normalizeText(text, root, placeholder) {
  let out = text;
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  out = escapeReplace(out, jsonRoot, placeholder);
  out = escapeReplace(out, root, placeholder);
  // 兜底：sessions 路径里的 `.jsonl` 只把 basename 换成 <sessionFile>（目录结构保留）
  out = out.replace(/([\\/])[^"\\/\r\n]+\.jsonl/g, (match, sep, offset, whole) =>
    whole.slice(0, offset).includes("sessions") ? `${sep}<sessionFile>.jsonl` : match,
  );
  // 会话文件名：`2026-01-01T00-00-00-000Z_<cwd 派生>.jsonl`（new / restore 派生）
  out = out.replace(
    /\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z_[^"\\\r\n*?<>|]+\.jsonl/g,
    "<sessionFile>.jsonl",
  );
  out = out.replace(
    /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g,
    "<uuid>",
  );
  out = out.replace(/"(id|parentId)":"[0-9a-f]{16}"/g, '"$1":"<id>"');
  out = out.replace(/"(id)":"[0-9a-f]{8}"/g, '"$1":"<id>"');
  out = out.replace(/recovered-[0-9a-f]{8}/g, "recovered-<id>");
  out = out.replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g, "<iso>");
  out = out.replace(/\d{4}-\d{2}-\d{2}/g, "<date>");
  out = out.replace(/http:\/\/127\.0\.0\.1:\d+\/v1/g, "<stub>");
  return out;
}

function replaceRootOnly(text, root) {
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  return escapeReplace(escapeReplace(text, jsonRoot, ROOT_PLACEHOLDER), root, ROOT_PLACEHOLDER);
}

function buildUrl(baseUrl, request) {
  const url = new URL(`${baseUrl}${request.path}`);
  for (const [key, value] of Object.entries(request.query ?? {})) {
    url.searchParams.set(key, value);
  }
  return url;
}

function ignoreFields(text, fields) {
  let out = text;
  for (const field of fields ?? []) {
    out = out.replace(new RegExp(`"${field}":\\{[^}]*\\}`, "g"), `"${field}":<ignored>`);
    out = out.replace(new RegExp(`"${field}":[^,}]+`, "g"), `"${field}":<ignored>`);
  }
  return out;
}

function extractReviewPrompt(outbound) {
  for (const request of outbound) {
    let parsed;
    try {
      parsed = JSON.parse(request.body);
    } catch {
      continue;
    }
    for (const message of parsed.messages ?? []) {
      if (
        message.role === "user" &&
        typeof message.content === "string" &&
        message.content.includes("Review the uncommitted changes below.")
      ) {
        return message.content;
      }
    }
  }
  return null;
}

function substituteRoot(value, root) {
  if (typeof value === "string") return value.split(ROOT_PLACEHOLDER).join(root);
  if (Array.isArray(value)) return value.map((item) => substituteRoot(item, root));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = substituteRoot(item, root);
    return out;
  }
  return value;
}

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-batches-"));
  let stub = null;
  try {
    await materializeTree(root, testCase.tree);
    const main = testCase.mainSession
      ? await materializeSession(root, testCase.mainSession)
      : null;
    const side = testCase.sideSession
      ? await materializeSession(root, testCase.sideSession)
      : null;
    await writeState(root, main, side);
    await materializeGit(root, testCase.gitSetup);

    const env = buildEnv(root, testCase.env);
    if (!testCase.useBuiltinPlugins) {
      env.MEOWCODE_BUILTIN_PLUGINS_DIR = path.join(root, "builtin-plugins");
    } else {
      env.MEOWCODE_BUILTIN_PLUGINS_DIR = builtinPluginsDir;
    }
    if (testCase.stub) {
      stub = await startStubProvider(testCase.stub.replies);
      env.MEOWCODE_PROVIDER_ID = "stub";
      env.MEOWCODE_PROVIDERS = JSON.stringify([
        {
          id: "stub",
          name: "Stub",
          protocol: "openai-chat-completions",
          baseUrl: stub.url,
          model: "stub-model",
          contextWindow: 200000,
          maxTokens: 8192,
          inputModalities: ["text", "image"],
          enabled: true,
        },
      ]);
    } else if (testCase.providers) {
      env.MEOWCODE_PROVIDER_ID = "stub";
      env.MEOWCODE_PROVIDERS = JSON.stringify([
        {
          id: "stub",
          name: "Stub",
          protocol: "openai-chat-completions",
          baseUrl: "http://127.0.0.1:9/v1",
          model: "stub-model",
          contextWindow: 200000,
          maxTokens: 8192,
          inputModalities: ["text", "image"],
          enabled: true,
        },
      ]);
    }

    const server = startNodeServer(env);
    const responses = [];
    const events = [];
    let eventAbort = null;
    let eventLoop = null;
    try {
      const baseUrl = await server.ready;
      // 订阅 SSE：写路由的广播（`plugins_changed` / `session_mode` …）按事件类型录下来。
      eventAbort = new AbortController();
      const stream = await fetch(`${baseUrl}/event`, {
        headers: { authorization: `Bearer ${TOKEN}`, accept: "text/event-stream" },
        signal: eventAbort.signal,
      });
      eventLoop = (async () => {
        const reader = stream.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        for (;;) {
          let chunk;
          try {
            chunk = await reader.read();
          } catch {
            return;
          }
          if (chunk.done) return;
          buffer += decoder.decode(chunk.value, { stream: true });
          let index;
          while ((index = buffer.indexOf("\n\n")) >= 0) {
            const frame = buffer.slice(0, index);
            buffer = buffer.slice(index + 2);
            for (const line of frame.split("\n")) {
              if (!line.startsWith("data:")) continue;
              try {
                const parsed = JSON.parse(line.slice(5).trim());
                if (parsed?.type && parsed.type !== "server.connected") {
                  events.push(parsed.type);
                }
              } catch {
                // 非 JSON 帧忽略
              }
            }
          }
        }
      })();
      for (const request of testCase.requests) {
        const headers = {};
        if (!request.anonymous) headers.authorization = `Bearer ${TOKEN}`;
        let body;
        if (request.rawBody !== undefined) {
          headers["content-type"] = "application/json";
          body = request.rawBody.split(ROOT_PLACEHOLDER).join(root);
        } else if (request.body !== undefined) {
          headers["content-type"] = "application/json";
          body = JSON.stringify(substituteRoot(request.body, root));
        }
        const response = await fetch(buildUrl(baseUrl, request), {
          method: request.method,
          headers,
          body,
        });
        const bodyText = replaceRootOnly(await response.text(), root);
        responses.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          bodyText: normalizeText(ignoreFields(bodyText, testCase.ignoreBodyFields), root, ROOT_PLACEHOLDER),
        });
      }
    } finally {
      // 最后一帧可能还在 undici 的读缓冲里：稍等一下再断流，事件类型才可复现。
      await new Promise((resolve) => setTimeout(resolve, 200));
      eventAbort?.abort();
      if (eventLoop) await Promise.race([eventLoop, new Promise((resolve) => setTimeout(resolve, 2_000))]);
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      if (server.child.exitCode === null) server.child.kill();
    }

    const outbound = (stub?.captured ?? []).map((request) => ({
      path: request.path,
      body: normalizeText(request.body, root, ROOT_PLACEHOLDER),
    }));
    const tree = await readTree(root, ROOT_PLACEHOLDER);

    const expect = {
      responses,
      outbound,
      events,
      tree,
    };
    if (testCase.reviewPrompt) {
      expect.reviewPrompt = extractReviewPrompt(stub?.captured ?? []);
      if (!expect.reviewPrompt) {
        throw new Error(`${testCase.name}: the reviewer prompt was not captured`);
      }
      expect.reviewPrompt = normalizeText(expect.reviewPrompt, root, ROOT_PLACEHOLDER);
    }
    return expect;
  } finally {
    stub?.close();
    if (process.env.KEEP) console.error(`kept ${root}`);
    else await rm(root, { recursive: true, force: true });
  }
}

// ---------------------------------------------------------------------------
// 插件创作三件套：最终定义（真服务端 /session/tools）+ 落盘文件树（同一份 dist 的宿主）
// ---------------------------------------------------------------------------

const HOST_WORKSPACE = `${ROOT_PLACEHOLDER}/workspace`;
const HOST_HOME = `${ROOT_PLACEHOLDER}`;

const toolCases = [
  {
    name: "authoring.create-plugin",
    tool: "create_plugin",
    arguments: {
      id: "word-count",
      name: "字数统计",
      description: "统计选中文本的字数",
      code:
        'export default (api) => {\n  api.registerTool({\n    name: "word_count",\n    description: "统计文本字数",\n    parameters: {\n      type: "object",\n      properties: { text: { type: "string" } },\n      required: ["text"],\n      additionalProperties: false,\n    },\n    execute: async (input) => ({ ok: true, output: String((input.text ?? "").length) }),\n  });\n};\n',
    },
  },
  {
    name: "authoring.create-plugin-with-ui",
    tool: "create_plugin",
    arguments: {
      id: "quick-note",
      name: "速记",
      description: "在输入框旁记一笔",
      code:
        'export default (api) => {\n  api.registerCommand({ name: "quick-note", description: "记一笔" });\n};\n',
      client:
        "return {\n  apply(ctx) {\n    ctx.slots.register(\"composer.actions\", () => null);\n  },\n};\n",
      panel: "<!doctype html>\n<html><body>quick note</body></html>\n",
    },
  },
  {
    name: "authoring.create-plugin-validation",
    tool: "create_plugin",
    arguments: {
      id: "Bad Id",
      name: "坏插件",
      description: "非法 id",
      code: "export default () => {};\n",
    },
  },
  {
    name: "authoring.create-skill",
    tool: "create_skill",
    arguments: {
      id: "weekly-report",
      name: "周报",
      description: "每周五汇总本周改动",
      body: "1. 汇总 git log\n2. 按模块分组\n3. 输出 Markdown\n",
      always: true,
    },
  },
  {
    name: "authoring.guide-section",
    tool: "plugin_authoring_guide",
    arguments: { section: "backend" },
  },
];

async function recordAuthoring() {
  const { createExtensionHost } = await import(
    pathToFileURL(path.join(repoRoot, "dist", "server", "extensions.js")).href
  );
  const { default: factory } = await import(
    pathToFileURL(
      path.join(repoRoot, "dist", "plugins", "builtin", "extension-authoring", "index.js"),
    ).href
  );
  const recorded = [];
  for (const toolCase of toolCases) {
    const root = await mkdtemp(path.join(os.tmpdir(), "meow-authoring-"));
    try {
      await mkdir(path.join(root, "workspace"), { recursive: true });
      const host = createExtensionHost({
        homeDir: root,
        onSkillCreated: () => undefined,
        onPluginsChanged: async () => ({}),
      });
      const tools = {};
      factory({
        host,
        logger: { info: () => undefined, warn: () => undefined, error: () => undefined },
        on: () => undefined,
        registerTool: (tool) => {
          tools[tool.name] = tool;
        },
        registerCommand: () => undefined,
        registerRpc: () => undefined,
      });
      const tool = tools[toolCase.tool];
      if (!tool) throw new Error(`${toolCase.name}: ${toolCase.tool} was not registered`);
      const result = await tool.execute(toolCase.arguments);
      const tree = await readTree(root, ROOT_PLACEHOLDER);
      recorded.push({
        ...toolCase,
        expect: {
          ok: result.ok,
          output: normalizeText(result.output ?? "", root, ROOT_PLACEHOLDER),
          tree,
        },
      });
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  }
  return recorded;
}

async function recordToolDefinitions() {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-tools-"));
  let server = null;
  try {
    const env = buildEnv(root, {}),
      workspace = path.join(root, "workspace");
    env.MEOWCODE_BUILTIN_PLUGINS_DIR = builtinPluginsDir;
    await mkdir(workspace, { recursive: true });
    server = startNodeServer(env);
    const baseUrl = await server.ready;
    const call = async (method, route, body) => {
      const response = await fetch(`${baseUrl}${route}`, {
        method,
        headers: {
          authorization: `Bearer ${TOKEN}`,
          ...(body !== undefined ? { "content-type": "application/json" } : {}),
        },
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      return { status: response.status, text: await response.text() };
    };
    const created = await call("POST", "/session/new", { cwd: workspace });
    if (created.status !== 200) throw new Error(`/session/new failed: ${created.text}`);
    const tools = await call("GET", "/session/tools");
    if (tools.status !== 200) throw new Error(`/session/tools failed: ${tools.text}`);
    const parsed = JSON.parse(tools.text);
    const wanted = ["plugin_authoring_guide", "create_skill", "create_plugin"];
    const definitions = {};
    for (const name of wanted) {
      const definition = (parsed.tools ?? []).find((tool) => tool.name === name);
      if (!definition) throw new Error(`/session/tools is missing ${name}`);
      definitions[name] = JSON.stringify(definition);
    }
    return definitions;
  } finally {
    if (server) {
      server.child.send({ type: "shutdown" }, () => undefined);
      await Promise.race([server.exited, new Promise((resolve) => setTimeout(resolve, 5_000))]);
      if (server.child.exitCode === null) server.child.kill();
    }
    await rm(root, { recursive: true, force: true });
  }
}

// ---------------------------------------------------------------------------
// record / check
// ---------------------------------------------------------------------------

function firstDifference(expected, expectedLabel, actual, actualLabel) {
  const left = Buffer.from(expected, "utf8");
  const right = Buffer.from(actual, "utf8");
  const shared = Math.min(left.length, right.length);
  let offset = 0;
  while (offset < shared && left[offset] === right[offset]) offset += 1;
  if (offset === left.length && offset === right.length) return "";
  const window = (bytes) => {
    const start = Math.max(0, offset - 80);
    const end = Math.min(bytes.length, offset + 80);
    return bytes.subarray(start, end).toString("utf8");
  };
  return `first difference at byte ${offset} (${expectedLabel} ${left.length} bytes, ${actualLabel} ${right.length})\n  expected …${window(left)}…\n  actual   …${window(right)}…`;
}

function treeDifference(expected, actual) {
  const keys = [...new Set([...Object.keys(expected), ...Object.keys(actual)])].sort();
  for (const key of keys) {
    if (expected[key] === actual[key]) continue;
    return `tree ${key} differs:\n  expected ${JSON.stringify(expected[key])}\n  actual   ${JSON.stringify(actual[key])}`;
  }
  return "";
}

async function record() {
  const recorded = [];
  for (const testCase of cases) {
    if (process.env.ONLY && !testCase.name.includes(process.env.ONLY)) continue;
    const expect = await recordCase(testCase);
    recorded.push({ ...testCase, expect });
    console.log(`recorded ${testCase.name}`);
  }
  const tools = await recordAuthoring();
  for (const toolCase of tools) console.log(`recorded ${toolCase.name}`);
  const definitions = await recordToolDefinitions();
  console.log("recorded tool definitions from GET /session/tools");
  if (process.env.ONLY) {
    console.log("ONLY is set: cases.json was not rewritten");
    return;
  }
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify(
      {
        token: TOKEN,
        rootPlaceholder: ROOT_PLACEHOLDER,
        cases: recorded,
        toolCases: tools,
        toolDefinitions: definitions,
      },
      null,
      2,
    )}\n`,
    "utf8",
  );
  console.log(
    `recorded ${recorded.length} route cases + ${tools.length} tool cases to ${path
      .relative(repoRoot, casesPath)
      .split(path.sep)
      .join("/")}`,
  );
}

async function check() {
  const expected = JSON.parse(await readFile(casesPath, "utf8"));
  if (expected.token !== TOKEN) throw new Error(`${casesPath} was recorded with another token`);
  let failures = 0;
  for (const testCase of expected.cases) {
    const actual = await recordCase(testCase);
    const want = testCase.expect;
    const problems = [];
    if (actual.responses.length !== want.responses.length) {
      problems.push(
        `response count ${actual.responses.length} != ${want.responses.length}`,
      );
    }
    for (const [index, wantResponse] of want.responses.entries()) {
      const response = actual.responses[index];
      if (!response) {
        problems.push(`response[${index}] missing`);
        continue;
      }
      if (response.status !== wantResponse.status) {
        problems.push(`response[${index}] status ${response.status} != ${wantResponse.status}`);
      }
      for (const key of ["contentType", "cacheControl"]) {
        if (response[key] !== wantResponse[key]) {
          problems.push(
            `response[${index}] ${key} ${JSON.stringify(response[key])} != ${JSON.stringify(wantResponse[key])}`,
          );
        }
      }
      if (testCase.compareBody !== false && response.bodyText !== wantResponse.bodyText) {
        problems.push(
          `response[${index}] body drifted\n${firstDifference(
            wantResponse.bodyText,
            "expected",
            response.bodyText,
            "actual",
          )}`,
        );
      }
    }
    if (JSON.stringify(actual.outbound) !== JSON.stringify(want.outbound)) {
      const left = JSON.stringify(want.outbound, null, 2);
      const right = JSON.stringify(actual.outbound, null, 2);
      problems.push(
        `outbound drifted (${want.outbound.length} -> ${actual.outbound.length})\n${firstDifference(left, "expected", right, "actual")}`,
      );
    }
    if (JSON.stringify(actual.events) !== JSON.stringify(want.events)) {
      problems.push(
        `events drifted ${JSON.stringify(want.events)} -> ${JSON.stringify(actual.events)}`,
      );
    }
    if (
      testCase.compareTree !== false &&
      actual.tree &&
      want.tree &&
      JSON.stringify(actual.tree) !== JSON.stringify(want.tree)
    ) {
      problems.push(`tree drifted\n${treeDifference(want.tree, actual.tree)}`);
    }
    if (testCase.reviewPrompt && actual.reviewPrompt !== want.reviewPrompt) {
      problems.push(
        `review prompt drifted\n${firstDifference(want.reviewPrompt, "expected", actual.reviewPrompt ?? "", "actual")}`,
      );
    }
    if (problems.length) {
      failures += 1;
      console.error(`${testCase.name}:\n  ${problems.join("\n  ")}`);
      continue;
    }
    console.log(`ok ${testCase.name}`);
  }
  const actualTools = await recordAuthoring();
  for (const [index, toolCase] of expected.toolCases.entries()) {
    const actual = actualTools[index];
    const want = toolCase.expect;
    if (JSON.stringify(actual?.expect) !== JSON.stringify(want)) {
      failures += 1;
      console.error(`${toolCase.name}:\n  tool result drifted`);
      continue;
    }
    console.log(`ok ${toolCase.name}`);
  }
  const actualDefinitions = await recordToolDefinitions();
  if (JSON.stringify(actualDefinitions) !== JSON.stringify(expected.toolDefinitions)) {
    failures += 1;
    console.error("tool definitions drifted");
  } else {
    console.log("ok tool definitions");
  }
  if (failures > 0) {
    throw new Error(`${failures} of ${expected.cases.length + expected.toolCases.length + 1} cases drifted; re-run \`record\``);
  }
  console.log(
    `all ${expected.cases.length} route cases + ${expected.toolCases.length} tool cases match the recording byte for byte`,
  );
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-batches-contract.mjs <record|check>");
  process.exitCode = 1;
}
