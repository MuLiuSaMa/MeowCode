#!/usr/bin/env node
/**
 * 会话回滚路由的契约 fixtures（`meowcode-rs/fixtures/rewind-routes/`）。
 *
 *   node scripts/rust-rewind-routes-contract.mjs record   起真实 Node 服务端，逐条请求录下
 *                                                          状态码 / `content-type` / `cache-control` /
 *                                                          响应体原文 / 请求后的磁盘树
 *   node scripts/rust-rewind-routes-contract.mjs check    重新跑一遍，与 `cases.json` 逐字节比对
 *
 * 覆盖三条路由：
 *   POST /session/rewind            计划（dryRun 默认）与应用（dryRun:false + planId）
 *   GET  /session/rewind/undoable   当前会话最近一次可撤销的回滚
 *   POST /session/rewind/undo       撤销计划 / 执行（含 both 模式的 switchBack）
 *
 * 每条用例从一份全新的临时树开始，`tree` 里放两块东西：
 *   - `workspace/**`：真实的文件内容；
 *   - `sessions/snapshots/<owner>/**`：检查点索引、blob、base.json、快照 state.json（冲突基线）。
 * 会话文件与 `sessions/state.json` 由 `session` 字段生成（与 routes-batch2 同款）。
 *
 * 不确定性归一化（fixture 里存的是归一化后的文本，Rust 侧按同一规则归一化后比对）：
 *   - 临时根 → `<root>`；
 *   - `plan-*` / `rw-*` → `<planId>` / `<rewindId>`；
 *   - UUID → `<derivedId>`，16 位十六进制条目 id / parentId → `<entryId>`；
 *   - 录制前 fixture 里没有的 ISO 时间戳 → `<ts>`（检查点时间戳因此保持原值）；
 *   - 派生会话的文件名 / 路径 → `<derivedSessionFile>` / `<derivedFile>`。
 */
import { fork } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "rewind-routes");
const casesPath = path.join(fixturesDir, "cases.json");
const serverScript = path.join(repoRoot, "dist", "server", "server.js");

const TOKEN = "rewind-routes-contract-token";
const ROOT_PLACEHOLDER = "<root>";
const OWNER = "contract-session";

const A1 = "v1\n";
const A2 = "v2\n";
const B2 = "new-file\n";
const C = "same\n";
const BIN1 = "\u0000bin-v1";
const BIN2 = "\u0000bin-v2";

const sha = (text) => createHash("sha256").update(Buffer.from(text, "utf8")).digest("hex");
const SHA = {
  a1: sha(A1),
  a2: sha(A2),
  b2: sha(B2),
  c: sha(C),
  bin1: sha(BIN1),
  bin2: sha(BIN2),
};

const snapshotPrefix = `sessions/snapshots/${OWNER}`;
const blobPath = (text) => {
  const digest = sha(text);
  return `${snapshotPrefix}/blobs/${digest.slice(0, 2)}/${digest}`;
};

const JSON_HEADERS = {
  contentType: "application/json; charset=utf-8",
  cacheControl: "no-store",
};

// ---- 可回滚会话的磁盘树 ----

/** 快照引用（checkpoint entry 里的 snapshot 字段）。 */
function snapshotRef(file, count, cwd) {
  return { ownerId: OWNER, file, count, bytes: 0, cwd };
}

function checkpointEntry(id, timestamp, label, snapshot) {
  return {
    type: "checkpoint",
    id,
    timestamp,
    auto: true,
    turnId: "t1",
    ...(label ? { label } : {}),
    fileChanges: [],
    ...(snapshot ? { snapshot } : {}),
  };
}

function messageEntry(id, parentId, role, content) {
  return {
    type: "message",
    id,
    parentId,
    timestamp: "2026-01-01T00:00:02.000Z",
    message: { role, content },
  };
}

/**
 * 标准会话：cp1 之前 a=v1；cp2 之后 a=v2、b 新建；bin.dat 是二进制。
 * cp2 的索引与快照 state.json 都反映「第二个回合结束后」的已知态，
 * 所以回滚到 cp1 不会把 Agent 自己的改动误判成外部修改。
 */
function rewindableSession() {
  const cwd = "<root>/workspace";
  const entries = [
    checkpointEntry(
      "cp1",
      "2026-01-01T00:00:01.000Z",
      "改 a",
      snapshotRef("index/cp1.json", 3, cwd),
    ),
    {
      type: "turn_start",
      id: "ts1",
      parentId: "cp1",
      timestamp: "2026-01-01T00:00:02.000Z",
      turnId: "t1",
      text: "改 a",
    },
    messageEntry("m1", "ts1", "user", "改 a"),
    messageEntry("m2", "m1", "assistant", "第一答"),
    {
      type: "turn_end",
      id: "te1",
      parentId: "m2",
      timestamp: "2026-01-01T00:00:03.000Z",
      turnId: "t1",
      status: "completed",
    },
    checkpointEntry(
      "cp2",
      "2026-01-01T00:00:04.000Z",
      "再来",
      snapshotRef("index/cp2.json", 4, cwd),
    ),
    {
      type: "turn_start",
      id: "ts2",
      parentId: "cp2",
      timestamp: "2026-01-01T00:00:05.000Z",
      turnId: "t2",
      text: "再来",
    },
    messageEntry("m3", "ts2", "user", "再来"),
    messageEntry("m4", "m3", "assistant", "第二答"),
    {
      type: "turn_end",
      id: "te2",
      parentId: "m4",
      timestamp: "2026-01-01T00:00:06.000Z",
      turnId: "t2",
      status: "completed",
    },
    {
      type: "checkpoint",
      id: "cp-nosnap",
      timestamp: "2026-01-01T00:00:07.000Z",
      auto: true,
      turnId: "t2",
      fileChanges: [],
    },
    {
      type: "title",
      id: "title1",
      parentId: "te2",
      timestamp: "2026-01-01T00:00:08.000Z",
      title: "回滚源会话",
    },
  ];
  return { file: "rewind-src.jsonl", cwd, entries };
}

function rewindableTree({ snapshotState = null } = {}) {
  const base = { "a.txt": SHA.a1, "b.txt": null, "c.txt": SHA.c, "bin.dat": SHA.bin1 };
  const index1 = { "a.txt": SHA.a1, "c.txt": SHA.c, "bin.dat": SHA.bin1 };
  const index2 = { "a.txt": SHA.a2, "b.txt": SHA.b2, "c.txt": SHA.c, "bin.dat": SHA.bin2 };
  const state = snapshotState ?? index2;
  return {
    "workspace/a.txt": A2,
    "workspace/b.txt": B2,
    "workspace/c.txt": C,
    "workspace/bin.dat": BIN2,
    [`${snapshotPrefix}/base.json`]: JSON.stringify(base),
    [`${snapshotPrefix}/index/cp1.json`]: JSON.stringify(index1),
    [`${snapshotPrefix}/index/cp2.json`]: JSON.stringify(index2),
    [`${snapshotPrefix}/state.json`]: JSON.stringify(state),
    [blobPath(A1)]: A1,
    [blobPath(A2)]: A2,
    [blobPath(B2)]: B2,
    [blobPath(C)]: C,
    [blobPath(BIN1)]: BIN1,
    [blobPath(BIN2)]: BIN2,
  };
}

/** 冲突场景：快照 state 还停在 cp1 的已知态，磁盘已经是 v2。 */
function staleStateTree() {
  return rewindableTree({
    snapshotState: { "a.txt": SHA.a1, "c.txt": SHA.c, "bin.dat": SHA.bin1 },
  });
}

/** cwd 变化 / 索引过期：只改 checkpoint 的 snapshot 引用。 */
function sessionWithRef(refFile, refCwd) {
  const session = rewindableSession();
  session.entries = session.entries.map((entry) =>
    entry.id === "cp1" && entry.snapshot
      ? { ...entry, snapshot: { ...entry.snapshot, file: refFile, cwd: refCwd } }
      : entry,
  );
  return session;
}

// ---- 撤销场景 ----

const REWIND_JOURNAL_FILES = [
  { path: "a.txt", before: SHA.a2, after: SHA.a1 },
  { path: "b.txt", before: SHA.b2, after: null },
];

function seededUndoTree({ mode, currentFile, currentId }) {
  const sourceFile = "<root>/sessions/rewind-src.jsonl";
  const snapshotPrefix = `sessions/snapshots/${OWNER}`;
  const journal = {
    version: 1,
    rewindId: mode === "both" ? "rw-seed-2" : "rw-seed-1",
    createdAt: "2026-01-03T00:00:00.000Z",
    mode,
    checkpointId: "cp1",
    sourceSessionId: "contract-session",
    sourceFilePath: sourceFile,
    files: REWIND_JOURNAL_FILES,
  };
  const tree = {
    "workspace/a.txt": A1,
    "workspace/bin.dat": BIN1,
    [`${snapshotPrefix}/base.json`]: JSON.stringify({
      "a.txt": SHA.a1,
      "b.txt": null,
      "c.txt": SHA.c,
      "bin.dat": SHA.bin1,
    }),
    [`${snapshotPrefix}/state.json`]: JSON.stringify({
      "a.txt": SHA.a1,
      "c.txt": SHA.c,
      "bin.dat": SHA.bin1,
    }),
    [`${snapshotPrefix}/journal/${journal.rewindId}.json`]: JSON.stringify(journal),
    [blobPath(A1)]: A1,
    [blobPath(A2)]: A2,
    [blobPath(B2)]: B2,
    [blobPath(C)]: C,
    [blobPath(BIN1)]: BIN1,
    [blobPath(BIN2)]: BIN2,
  };
  const rewindEntry = {
    type: "rewind",
    id: "rewind-entry-1",
    parentId: "m2",
    timestamp: "2026-01-03T00:00:00.000Z",
    checkpointId: "cp1",
    mode,
    journal: journal.rewindId,
    ...(mode === "both" ? { derivedSessionId: currentId } : {}),
    sourceSessionId: "contract-session",
    fileCount: 2,
  };
  return {
    tree,
    session: {
      file: currentFile,
      cwd: "<root>/workspace",
      header: {
        type: "session",
        version: 2,
        id: currentId,
        cwd: "<root>/workspace",
        createdAt: "2026-01-02T00:00:00.000Z",
        ...(mode === "both"
          ? {
              parentSessionId: "contract-session",
              rootSessionId: "contract-session",
              snapshotOwnerId: OWNER,
            }
          : {}),
      },
      entries: [
        messageEntry("m1", null, "user", "改 a"),
        messageEntry("m2", "m1", "assistant", "第一答"),
        rewindEntry,
        ...(mode === "both"
          ? []
          : [
              {
                type: "title",
                id: "title1",
                parentId: "rewind-entry-1",
                timestamp: "2026-01-03T00:00:01.000Z",
                title: "回滚源会话",
              },
            ]),
      ],
    },
    extra: mode === "both" ? { sourceFile } : null,
  };
}

/** both 模式撤销后要 switchBack 的源会话文件。 */
function sourceSessionTree() {
  const session = {
    file: "rewind-src.jsonl",
    cwd: "<root>/workspace",
    header: {
      type: "session",
      version: 2,
      id: "contract-session",
      cwd: "<root>/workspace",
      createdAt: "2026-01-01T00:00:00.000Z",
    },
    entries: [
      {
        type: "title",
        id: "title-src",
        parentId: null,
        timestamp: "2026-01-01T00:00:08.000Z",
        title: "回滚源会话",
      },
    ],
  };
  return session;
}

// ---- 用例 ----

const planCode = {
  method: "POST",
  path: "/session/rewind",
  body: { checkpointId: "cp1", mode: "code", dryRun: true },
  capture: { planId: "planId" },
};

const cases = [
  {
    name: "plan.code",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [planCode],
  },
  {
    name: "plan.defaults-to-both-and-dry-run",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [{ method: "POST", path: "/session/rewind", body: { checkpointId: "cp1" } }],
  },
  {
    name: "plan.keep-new-files",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", mode: "code", dryRun: true, keepNewFiles: true },
      },
    ],
  },
  {
    name: "plan.conversation-without-snapshot",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp-nosnap", mode: "conversation" },
      },
    ],
  },
  {
    name: "plan.errors",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [
      { method: "POST", path: "/session/rewind", body: {} },
      { method: "POST", path: "/session/rewind", body: { checkpointId: "  " } },
      { method: "POST", path: "/session/rewind", body: { checkpointId: "nowhere" } },
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", filePath: "../escape.jsonl" },
      },
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp-nosnap", mode: "code" },
      },
    ],
  },
  {
    name: "plan.cwd-changed",
    tree: rewindableTree(),
    session: sessionWithRef("index/cp1.json", "<root>/elsewhere"),
    steps: [planCode],
  },
  {
    name: "plan.snapshot-expired",
    tree: rewindableTree(),
    session: sessionWithRef("index/gone.json", "<root>/workspace"),
    steps: [planCode],
  },
  {
    name: "plan.conflict-needs-force",
    tree: staleStateTree(),
    session: rewindableSession(),
    steps: [
      { ...planCode },
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", mode: "code", dryRun: false, planId: "<planId>" },
      },
    ],
  },
  {
    name: "apply.code",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [
      { ...planCode },
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", mode: "code", dryRun: false, planId: "<planId>" },
      },
    ],
  },
  {
    name: "apply.plan-expired",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", mode: "code", dryRun: false },
      },
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", mode: "code", dryRun: false, planId: "plan-nope-0000" },
      },
    ],
  },
  {
    name: "apply.both-derives-a-session",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [
      { method: "POST", path: "/session/rewind", body: { checkpointId: "cp1", dryRun: true }, capture: { planId: "planId" } },
      {
        method: "POST",
        path: "/session/rewind",
        body: { checkpointId: "cp1", dryRun: false, planId: "<planId>" },
      },
    ],
  },
  {
    name: "undoable.none",
    tree: rewindableTree(),
    session: rewindableSession(),
    steps: [{ method: "GET", path: "/session/rewind/undoable" }],
  },
  {
    name: "undoable.success",
    ...seededUndoTree({ mode: "code", currentFile: "rewind-current.jsonl", currentId: OWNER }),
    steps: [{ method: "GET", path: "/session/rewind/undoable" }],
  },
  {
    name: "undo.plan",
    ...seededUndoTree({ mode: "code", currentFile: "rewind-current.jsonl", currentId: OWNER }),
    steps: [{ method: "POST", path: "/session/rewind/undo", body: { dryRun: true } }],
  },
  {
    name: "undo.apply.code",
    ...seededUndoTree({ mode: "code", currentFile: "rewind-current.jsonl", currentId: OWNER }),
    steps: [{ method: "POST", path: "/session/rewind/undo", body: {} }],
  },
  {
    name: "undo.errors",
    ...seededUndoTree({ mode: "code", currentFile: "rewind-current.jsonl", currentId: OWNER }),
    steps: [
      { method: "POST", path: "/session/rewind/undo", body: { rewindId: "rw-nope-1" } },
      { method: "POST", path: "/session/rewind/undo", body: { rewindId: "rw-nope-2", force: true } },
    ],
  },
  (() => {
    const seed = seededUndoTree({
      mode: "code",
      currentFile: "rewind-current.jsonl",
      currentId: OWNER,
    });
    return {
      name: "undo.needs-force",
      // 撤销后又被外部改过：磁盘既不等于 before 也不等于 after → 冲突
      tree: { ...seed.tree, "workspace/a.txt": "v3\n" },
      session: seed.session,
      steps: [
        { method: "POST", path: "/session/rewind/undo", body: { dryRun: true } },
        { method: "POST", path: "/session/rewind/undo", body: {} },
      ],
    };
  })(),
  (() => {
    const seed = seededUndoTree({
      mode: "both",
      currentFile: "rewind-derived.jsonl",
      currentId: "derived-session",
    });
    const source = sourceSessionTree();
    const lines = [
      JSON.stringify(source.header),
      ...source.entries.map((entry) => JSON.stringify(entry)),
    ];
    return {
      name: "undo.apply.both-switch-back",
      tree: { ...seed.tree, "sessions/rewind-src.jsonl": `${lines.join("\n")}\n` },
      session: seed.session,
      steps: [{ method: "POST", path: "/session/rewind/undo", body: {} }],
    };
  })(),
  {
    name: "errors.no-session",
    tree: {},
    steps: [
      { method: "POST", path: "/session/rewind", body: { checkpointId: "cp1" } },
      { method: "GET", path: "/session/rewind/undoable" },
      { method: "POST", path: "/session/rewind/undo", body: {} },
    ],
  },
];

// 把 both 撤销的源会话文件补成真实 JSONL（上面用 null 占位，record 前统一处理）
for (const testCase of cases) {
  if (testCase.tree?.["sessions/rewind-src.jsonl"] === null) {
    delete testCase.tree["sessions/rewind-src.jsonl"];
    const source = sourceSessionTree();
    const lines = [
      JSON.stringify(source.header),
      ...source.entries.map((entry) => JSON.stringify(entry)),
    ];
    testCase.tree["sessions/rewind-src.jsonl"] = `${lines.join("\n")}\n`;
  }
}

// ---- 录制 ----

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


async function materializeTree(root, tree) {
  for (const [relative, content] of Object.entries(tree ?? {})) {
    if (content === null) throw new Error(`fixture ${relative} has no content`);
    const file = path.join(root, relative);
    await mkdir(path.dirname(file), { recursive: true });
    // JSON 文件里的占位符要换成「JSON 转义后」的根（Windows 路径带反斜杠）；
    // 纯文本工作区文件用原始路径。
    const escapedRoot = JSON.stringify(root).slice(1, -1);
    const materialized = relative.startsWith("sessions/")
      ? content.split(ROOT_PLACEHOLDER).join(escapedRoot)
      : content.split(ROOT_PLACEHOLDER).join(root);
    await writeFile(file, materialized, "utf8");
  }
}

function substituteRoot(value, root) {
  if (typeof value === "string") return value.split(ROOT_PLACEHOLDER).join(root);
  if (Array.isArray(value)) return value.map((item) => substituteRoot(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, substituteRoot(item, root)]),
    );
  }
  return value;
}

async function materializeSession(root, session) {
  const sessionsDir = path.join(root, "sessions");
  await mkdir(sessionsDir, { recursive: true });
  const file = path.join(sessionsDir, session.file);
  const header = session.header ?? {
    type: "session",
    version: 1,
    id: OWNER,
    cwd: session.cwd,
    createdAt: "2026-01-01T00:00:00.000Z",
  };
  const lines = [
    JSON.stringify(substituteRoot({ ...header, cwd: header.cwd ?? session.cwd }, root)),
    ...(session.entries ?? []).map((entry) => JSON.stringify(substituteRoot(entry, root))),
  ];
  await writeFile(file, `${lines.join("\n")}\n`, "utf8");
  await writeFile(
    path.join(sessionsDir, "state.json"),
    JSON.stringify({ version: 1, lastSessionFile: file, updatedAt: "2026-01-01T00:00:00.000Z" }),
    "utf8",
  );
}

async function readTree(root) {
  const out = {};
  const walk = async (dir, prefix, skip) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const relative = `${prefix}/${entry.name}`;
      const absolute = path.join(dir, entry.name);
      if (relative.startsWith("sessions/index.json")) continue;
      if (skip?.some((value) => relative === value || relative.startsWith(`${value}/`))) continue;
      if (entry.isDirectory()) {
        await walk(absolute, relative, skip);
      } else {
        out[relative] = await readFile(absolute, "utf8");
      }
    }
  };
  await walk(path.join(root, "workspace"), "workspace", ["workspace/.meowcode"]);
  await walk(path.join(root, "sessions"), "sessions", [
    "sessions/index.json",
    "sessions/.search",
    "sessions/assets",
    "sessions/side",
  ]);
  return out;
}

// ---- 归一化 ----

const PLAN_ID = /\bplan-[0-9a-z]+-[0-9a-z]+\b/g;
const REWIND_ID = /\brw-[0-9a-z]+-[0-9a-z]+\b/g;
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
const ENTRY_ID = /"id":"[0-9a-f]{16}"/g;
const PARENT_ENTRY_ID = /"parentId":"[0-9a-f]{16}"/g;
const ISO = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/g;

function fixedIsoSet(testCase) {
  const fixed = new Set();
  const scan = (value) => {
    if (typeof value === "string") {
      for (const match of value.match(ISO) ?? []) fixed.add(match);
    } else if (Array.isArray(value)) {
      for (const item of value) scan(item);
    } else if (value && typeof value === "object") {
      for (const item of Object.values(value)) scan(item);
    }
  };
  scan(testCase.tree ?? {});
  scan(testCase.session?.header ?? {});
  scan(testCase.session?.entries ?? []);
  return fixed;
}

function replaceRoot(text, root) {
  const jsonRoot = JSON.stringify(root).slice(1, -1);
  return text.split(jsonRoot).join(ROOT_PLACEHOLDER).split(root).join(ROOT_PLACEHOLDER);
}

function replaceIso(text, fixed) {
  return text.replace(ISO, (match) => (fixed.has(match) ? match : "<ts>"));
}

function normalizeText(text, root, fixed, vars = {}) {
  let out = text;
  if (vars.derivedPath) {
    const escaped = JSON.stringify(vars.derivedPath).slice(1, -1);
    out = out.split(escaped).join("<derivedFile>").split(vars.derivedPath).join("<derivedFile>");
  }
  out = replaceRoot(out, root);
  out = out.replace(PLAN_ID, "<planId>").replace(REWIND_ID, "<rewindId>");
  out = out.replace(UUID, "<derivedId>");
  out = out.replace(ENTRY_ID, '"id":"<entryId>"').replace(PARENT_ENTRY_ID, '"parentId":"<entryId>"');
  out = replaceIso(out, fixed);
  return out;
}

function knownSessionFiles(testCase) {
  const known = new Set();
  if (testCase.session?.file) known.add(testCase.session.file);
  for (const key of Object.keys(testCase.tree ?? {})) {
    const match = /^sessions\/([^/]+\.jsonl)$/.exec(key);
    if (match) known.add(match[1]);
  }
  return known;
}

function normalizeTree(tree, root, fixed, vars = {}, known = new Set()) {
  const out = {};
  for (const [key, content] of Object.entries(tree)) {
    let nextKey = normalizeText(key, root, fixed, vars);
    const match = /^sessions\/([^/]+\.jsonl)$/.exec(nextKey);
    if (match && !known.has(match[1])) {
      nextKey = "sessions/<derivedSessionFile>";
    }
    out[nextKey] = normalizeText(content, root, fixed, vars);
  }
  return out;
}

function substitute(value, vars) {
  if (typeof value === "string") {
    return value.split("<planId>").join(vars.planId ?? "<planId>");
  }
  if (Array.isArray(value)) return value.map((item) => substitute(item, vars));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, substitute(item, vars)]));
  }
  return value;
}

function captureVars(vars, body, capture) {
  for (const [name, field] of Object.entries(capture ?? {})) {
    const value = field.split(".").reduce((current, part) => current?.[part], body);
    if (typeof value === "string") vars[name] = value;
  }
}

async function recordCase(testCase) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-rewind-routes-"));
  const token = TOKEN;
  try {
    await materializeTree(root, testCase.tree);
    if (testCase.session) await materializeSession(root, testCase.session);
    const env = buildEnv(root, token);
    const server = startNodeServer(env);
    const fixed = fixedIsoSet(testCase);
    const vars = { sessionFile: testCase.session?.file };
    const expects = [];
    try {
      const baseUrl = await server.ready;
      for (const step of testCase.steps) {
        const headers = {};
        if (!step.anonymous) headers.authorization = `Bearer ${token}`;
        const body = step.body === undefined ? undefined : substitute(step.body, vars);
        if (body !== undefined) headers["content-type"] = "application/json";
        const response = await fetch(`${baseUrl}${step.path}`, {
          method: step.method,
          headers,
          body: body === undefined ? undefined : JSON.stringify(body),
        });
        const rawText = await response.text();
        let parsed = null;
        try {
          parsed = JSON.parse(rawText);
        } catch {
          parsed = null;
        }
        captureVars(vars, parsed, step.capture);
        if (parsed && typeof parsed.filePath === "string" && typeof parsed.createdAt === "string") {
          vars.derivedPath = parsed.filePath;
        }
        expects.push({
          status: response.status,
          contentType: response.headers.get("content-type"),
          cacheControl: response.headers.get("cache-control"),
          bodyText: normalizeText(rawText, root, fixed, vars),
        });
      }
      const tree = await readTree(root);
      return {
        steps: expects,
        tree: normalizeTree(tree, root, fixed, vars, knownSessionFiles(testCase)),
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
    console.log(`recording ${testCase.name}`);
    const expect = await recordCase(testCase);
    recorded.push({ ...testCase, expect });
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
  const expectedFile = JSON.parse(await readFile(casesPath, "utf8"));
  if (expectedFile.token !== TOKEN) throw new Error(`${casesPath} was recorded with another token`);
  let failures = 0;
  for (const expectedCase of expectedFile.cases) {
    const actual = await recordCase(expectedCase);
    const problems = [];
    for (let index = 0; index < expectedCase.steps.length; index += 1) {
      const want = expectedCase.expect.steps[index];
      const got = actual.steps[index];
      if (!got) {
        problems.push(`step ${index} missing`);
        continue;
      }
      if (got.status !== want.status) problems.push(`step ${index}: status ${got.status} != ${want.status}`);
      for (const key of ["contentType", "cacheControl"]) {
        if (got[key] !== want[key]) problems.push(`step ${index}: ${key} ${got[key]} != ${want[key]}`);
      }
      if (got.bodyText !== want.bodyText) {
        problems.push(`step ${index}: body drifted\n${firstDifference(want.bodyText, got.bodyText)}`);
      }
    }
    if (JSON.stringify(actual.tree) !== JSON.stringify(expectedCase.expect.tree)) {
      problems.push(`tree drifted\n${treeDifference(expectedCase.expect.tree, actual.tree)}`);
    }
    if (problems.length) {
      failures += 1;
      console.error(`${expectedCase.name}:\n  ${problems.join("\n  ")}`);
      continue;
    }
    console.log(`ok ${expectedCase.name}`);
  }
  if (failures > 0) {
    throw new Error(`${failures} of ${expectedFile.cases.length} cases drifted; re-run \`record\``);
  }
  console.log(`all ${expectedFile.cases.length} cases match the recording byte for byte`);
}

const command = process.argv[2];
if (command === "record") {
  await record();
} else if (command === "check") {
  await check();
} else {
  console.error("usage: node scripts/rust-rewind-routes-contract.mjs <record|check>");
  process.exitCode = 1;
}
