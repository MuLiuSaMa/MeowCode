#!/usr/bin/env node
/**
 * 快照 / 回滚契约 fixtures（`meowcode-rs/fixtures/snapshot/`）。
 *
 *   node scripts/rust-snapshot-contract.mjs record             重新录制全部用例
 *   node scripts/rust-snapshot-contract.mjs record <name-filter>  只录匹配的用例
 *
 * Node 是唯一事实来源：用 `dist/agent/snapshot-store.js` 与 `dist/server/rewind.js`
 * 跑同一条步骤序列，把每一步的返回值、最终文件树、journal 原始字节与 blob 内容落盘。
 *
 * # 确定性
 *
 * - `globalThis.Date` 换成脚本时钟：初始值取 case.clockMs，`setClock` 步进；`new Date()`
 *   与 `Date.now()` 都读它。mtime 一律用 `setMtime` 显式设置（GC 只比较先后与年龄）。
 * - `planId` / `rewindId` 来自 `Date.now().toString(36)` + `Math.random()`，本身随机；
 *   录制时把实际消耗的 id 按顺序写进 `cases.json` 的 `env`，Rust 用脚本化 id 源回放。
 * - 唯一归一化是临时根目录 `<root>`：路径入参替换成真实路径，输出 / 文件内容换回占位符。
 *
 * # 目录布局
 *
 *   fixtures/snapshot/cases.json            用例表（含 env ids）
 *   fixtures/snapshot/<case>/expected.json  每步结果（错误码 / 文案逐字比）
 *   fixtures/snapshot/<case>/tree/**        最终文件树（JSON 里的根路径已换成 <root>）
 *   fixtures/snapshot/<case>/tree.json      文件清单（路径 / 字节数 / sha256）
 *   fixtures/snapshot/<case>/journal/<id>.json   journal 原始字节
 *   fixtures/snapshot/<case>/blobs/<sha>         blob 原始字节
 */
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, rm, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "snapshot");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const snapshots = await load("dist/agent/snapshot-store.js");
const rewind = await load("dist/server/rewind.js");
const { SnapshotStore, buildTarget, hashFileBytes } = snapshots;
const {
  RewindError,
  planRewind,
  applyRewind,
  planUndo,
  applyUndo,
  findUndoable,
} = rewind;

// ---------------------------------------------------------------------------
// 确定性时钟
// ---------------------------------------------------------------------------

const RealDate = Date;
let fakeNow = 0;

globalThis.Date = class extends RealDate {
  constructor(...args) {
    if (args.length === 0) super(fakeNow);
    else super(...args);
  }

  static now() {
    return fakeNow;
  }
};

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

const sha = (text) => createHash("sha256").update(Buffer.from(text, "utf8")).digest("hex");
const b64 = (bytes) => Buffer.from(bytes).toString("base64");
const DAY = 24 * 60 * 60 * 1000;

let currentRoot = "";

function expand(text) {
  return typeof text === "string" ? text.split("<root>").join(currentRoot) : text;
}

function expandDeep(value) {
  if (typeof value === "string") return expand(value);
  if (Array.isArray(value)) return value.map(expandDeep);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = expandDeep(item);
    return out;
  }
  return value;
}

function replaceRootDeep(value) {
  if (typeof value === "string") return value.split(currentRoot).join("<root>");
  if (Array.isArray(value)) return value.map(replaceRootDeep);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) {
      out[replaceRootDeep(key)] = replaceRootDeep(item);
    }
    return out;
  }
  return value;
}

function decodeContent(step) {
  if (typeof step.base64 === "string") return Buffer.from(step.base64, "base64");
  return Buffer.from(step.content ?? "", "utf8");
}

function isUtf8(bytes) {
  try {
    new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    return true;
  } catch {
    return false;
  }
}

function replaceBuffer(haystack, needle, replacement) {
  if (needle.length === 0) return haystack;
  const parts = [];
  let offset = 0;
  for (;;) {
    const index = haystack.indexOf(needle, offset);
    if (index < 0) {
      parts.push(haystack.subarray(offset));
      break;
    }
    parts.push(haystack.subarray(offset, index));
    parts.push(Buffer.from(replacement));
    offset = index + needle.length;
  }
  return Buffer.concat(parts);
}

function rootForms() {
  const escaped = JSON.stringify(currentRoot).slice(1, -1);
  return { raw: currentRoot, escaped };
}

function toPlaceholder(bytes, json) {
  const { raw, escaped } = rootForms();
  if (json) return replaceBuffer(bytes, Buffer.from(escaped), Buffer.from("<root>"));
  return replaceBuffer(bytes, Buffer.from(raw), Buffer.from("<root>"));
}

async function writeFixtureFile(relative, bytes) {
  const target = path.join(fixturesDir, relative);
  await mkdir(path.dirname(target), { recursive: true });
  await writeFile(target, bytes);
}

async function walk(root, relative = "") {
  const directory = relative ? path.join(root, relative) : root;
  const entries = await readdir(directory, { withFileTypes: true });
  const files = [];
  for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name, "en"))) {
    const next = relative ? `${relative}/${entry.name}` : entry.name;
    if (entry.isDirectory()) files.push(...(await walk(root, next)));
    else if (entry.isFile()) files.push(next);
  }
  return files;
}

function isJsonFile(relative) {
  return relative.endsWith(".json") || relative.endsWith(".jsonl");
}

// ---------------------------------------------------------------------------
// 用例定义
// ---------------------------------------------------------------------------

const CLOCK = 1_767_351_845_000; // 2026-01-02T05:44:05.000Z
const STORE = "<root>/sessions/snapshots/owner-1";
const WS = "<root>/ws";
const SESSION_FILE = "<root>/sessions/sess-main.jsonl";

const session = (extra = {}) => ({
  id: "sess-main",
  filePath: SESSION_FILE,
  cwd: WS,
  entries: [{ type: "session", id: "sess-main" }],
  messageCount: 0,
  lastRewind: null,
  ...extra,
});

const target = (relative) => ({ path: relative, file: `${WS}/${relative}` });

const cases = [
  // -------------------------------------------------------------------------
  {
    name: "store.observe",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, maxBlobBytes: 8, gcInterval: 0, keepCheckpoints: 3 },
    sessions: { main: session() },
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "one" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "writeFile", path: `${WS}/a.txt`, content: "two\n" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "writeFile", path: `${WS}/b.txt`, content: "0123456789" },
      { op: "noteBefore", targets: [target("b.txt")] },
      { op: "noteAfter", targets: [target("b.txt")] },
      { op: "writeFile", path: `${WS}/d.txt`, content: "same" },
      { op: "noteAfter", targets: [target("d.txt")] },
      { op: "writeFile", path: `${WS}/e.txt`, content: "same" },
      { op: "noteAfter", targets: [target("e.txt")] },
      { op: "deleteFile", path: `${WS}/a.txt` },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "checkpoint", id: "cp1" },
      { op: "state" },
      { op: "readIndex", file: "index/cp1.json" },
      { op: "readIndex", file: "index/../base.json" },
      { op: "restart" },
      { op: "ensureState" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "three" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "checkpoint", id: "cp2" },
      { op: "readBlob", sha: "not-a-sha" },
      { op: "readBlob", sha: "0".repeat(64) },
      { op: "ensureBlob", content: "same" },
      { op: "ensureBlob", content: "different" },
      { op: "journalFile", name: "rw-abc_123" },
      { op: "journalFile", name: "../evil" },
      { op: "hashFile", path: `${WS}/a.txt` },
      { op: "buildTarget", index: { "x.txt": sha("x"), "y.txt": null }, base: { "y.txt": sha("y"), "z.txt": null } },
      { op: "isTracked", path: "a.txt" },
      { op: "isTracked", path: "ghost.txt" },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "store.gc-window",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 0, keepCheckpoints: 3 },
    sessions: {},
    steps: [
      { op: "writeFile", path: `${WS}/keep.txt`, content: "keep" },
      { op: "noteBefore", targets: [target("keep.txt")] },
      { op: "noteAfter", targets: [target("keep.txt")] },
      { op: "writeFile", path: `${WS}/orphan.txt`, content: "orphan" },
      { op: "noteAfter", targets: [target("orphan.txt")] },
      { op: "writeFile", path: `${WS}/drop.txt`, content: "drop" },
      { op: "noteAfter", targets: [target("drop.txt")] },
      { op: "checkpoint", id: "cp1" },
      { op: "setMtime", path: `${STORE}/index/cp1.json`, ms: CLOCK - 6000 },
      { op: "forget", path: "orphan.txt" },
      { op: "checkpoint", id: "cp2" },
      { op: "setMtime", path: `${STORE}/index/cp2.json`, ms: CLOCK - 5000 },
      { op: "forget", path: "drop.txt" },
      { op: "checkpoint", id: "cp3" },
      { op: "setMtime", path: `${STORE}/index/cp3.json`, ms: CLOCK - 4000 },
      { op: "checkpoint", id: "cp4" },
      { op: "setMtime", path: `${STORE}/index/cp4.json`, ms: CLOCK - 3000 },
      { op: "ensureBlob", content: "journal-live" },
      { op: "ensureBlob", content: "journal-drop" },
      { op: "writeFile", path: `${STORE}/blobs/aa/notasha`, content: "junk" },
      { op: "writeFile", path: `${STORE}/blobs/loose.txt`, content: "loose" },
      ...journalFixture(STORE, "j0", { mtime: CLOCK - 8 * DAY, before: null, after: null }),
      ...journalFixture(STORE, "j1", { mtime: CLOCK - 1 * DAY, before: sha("journal-live"), after: null }),
      ...journalFixture(STORE, "j2", { mtime: CLOCK - 2 * DAY, before: null, after: null }),
      ...journalFixture(STORE, "j3", { mtime: CLOCK - 3 * DAY, before: null, after: null }),
      ...journalFixture(STORE, "j4", { mtime: CLOCK - 4 * DAY, before: null, after: null }),
      ...journalFixture(STORE, "j5", { mtime: CLOCK - 5 * DAY, before: null, after: null }),
      ...journalFixture(STORE, "j6", { mtime: CLOCK - 6 * DAY, before: sha("journal-drop"), after: null }),
      { op: "gc", keep: 3 },
      { op: "readIndex", file: "index/cp1.json" },
      { op: "readIndex", file: "index/cp2.json" },
      { op: "readIndex", file: "index/cp3.json" },
      { op: "readIndex", file: "index/cp4.json" },
      { op: "readBlob", sha: sha("keep") },
      { op: "readBlob", sha: sha("orphan") },
      { op: "readBlob", sha: sha("drop") },
      { op: "readBlob", sha: sha("journal-live") },
      { op: "readBlob", sha: sha("journal-drop") },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "store.gc-auto",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 2, keepCheckpoints: 2 },
    sessions: {},
    steps: [
      { op: "writeFile", path: `${WS}/orphan.txt`, content: "orphan" },
      { op: "noteAfter", targets: [target("orphan.txt")] },
      { op: "checkpoint", id: "cp1" },
      { op: "forget", path: "orphan.txt" },
      { op: "checkpoint", id: "cp2" },
      { op: "readIndex", file: "index/cp1.json" },
      { op: "readIndex", file: "index/cp2.json" },
      { op: "readBlob", sha: sha("orphan") },
      { op: "checkpoint", id: "cp3" },
      { op: "readBlob", sha: sha("orphan") },
      { op: "checkpoint", id: "cp4" },
      { op: "readIndex", file: "index/cp1.json" },
      { op: "readIndex", file: "index/cp2.json" },
      { op: "readIndex", file: "index/cp3.json" },
      { op: "readIndex", file: "index/cp4.json" },
      { op: "readBlob", sha: sha("orphan") },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "store.gc-off",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 0, keepCheckpoints: 1 },
    sessions: {},
    steps: [
      { op: "writeFile", path: `${WS}/orphan.txt`, content: "orphan" },
      { op: "noteAfter", targets: [target("orphan.txt")] },
      { op: "checkpoint", id: "cp1" },
      { op: "forget", path: "orphan.txt" },
      { op: "checkpoint", id: "cp2" },
      { op: "checkpoint", id: "cp3" },
      { op: "readIndex", file: "index/cp1.json" },
      { op: "readIndex", file: "index/cp2.json" },
      { op: "readIndex", file: "index/cp3.json" },
      { op: "readBlob", sha: sha("orphan") },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "store.state-seed",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 0, keepCheckpoints: 5 },
    sessions: {},
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "v1" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "checkpoint", id: "cp1" },
      { op: "setMtime", path: `${STORE}/index/cp1.json`, ms: CLOCK - 1000 },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v2" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "checkpoint", id: "cp2" },
      { op: "setMtime", path: `${STORE}/index/cp2.json`, ms: CLOCK - 5000 },
      { op: "deleteFile", path: `${STORE}/state.json` },
      { op: "restart" },
      { op: "ensureState" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v3" },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "restart" },
      { op: "ensureState" },
      { op: "writeFile", path: `${STORE}/state.json`, content: "{bad" },
      { op: "restart" },
      { op: "ensureState" },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "rewind.code",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, maxBlobBytes: 32, gcInterval: 0, keepCheckpoints: 5 },
    sessions: { main: session() },
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "v1\nline2\n" },
      { op: "writeFile", path: `${WS}/b.txt`, content: "old\n" },
      { op: "writeFile", path: `${WS}/too.txt`, content: "this content is longer than sixteen" },
      { op: "writeFile", path: `${WS}/bin.dat`, base64: b64([0, 1, 2, 3, 255]) },
      {
        op: "noteBefore",
        targets: [target("a.txt"), target("b.txt"), target("too.txt"), target("bin.dat")],
      },
      {
        op: "noteAfter",
        targets: [target("a.txt"), target("b.txt"), target("too.txt"), target("bin.dat")],
      },
      { op: "appendCheckpoint", session: "main", id: "cp1", label: "第一轮" },
      { op: "appendMessage", session: "main" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v2\nline2\nline3\n" },
      { op: "deleteFile", path: `${WS}/b.txt` },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "noteBefore", targets: [target("b.txt")] },
      { op: "noteAfter", targets: [target("b.txt")] },
      { op: "noteBefore", targets: [target("c.txt")] },
      { op: "writeFile", path: `${WS}/c.txt`, content: "new\n" },
      { op: "noteAfter", targets: [target("c.txt")] },
      { op: "writeFile", path: `${WS}/bin.dat`, base64: b64([0, 9, 9, 9, 255]) },
      { op: "noteBefore", targets: [target("bin.dat")] },
      { op: "noteAfter", targets: [target("bin.dat")] },
      { op: "writeFile", path: `${WS}/d.txt`, content: "untouched-by-agent" },
      { op: "appendMessage", session: "main" },
      { op: "appendCheckpoint", session: "main", id: "cp2" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v3\nline2\nline3\nline4\n" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "noteBefore", targets: [target("f.txt")] },
      { op: "writeFile", path: `${WS}/f.txt`, content: "later\n" },
      { op: "noteAfter", targets: [target("f.txt")] },
      { op: "appendMessage", session: "main" },
      { op: "writeFile", path: `${WS}/c.txt`, content: "externally-changed\n" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code" },
      { op: "applyRewind", force: false },
      { op: "applyRewind", force: true },
      { op: "state" },
      { op: "recordLastRewind", session: "main" },
      { op: "findUndoable", session: "main" },
      { op: "planUndo", session: "main" },
      { op: "applyUndo", force: true },
      { op: "state" },
      { op: "findUndoable", session: "main" },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "rewind.conflicts",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, maxBlobBytes: 1024, gcInterval: 0, keepCheckpoints: 5 },
    sessions: { main: session() },
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "v1" },
      { op: "writeFile", path: `${WS}/outside.txt`, content: "out-v1" },
      {
        op: "noteBefore",
        targets: [target("a.txt"), { path: `${WS}/outside.txt`, file: `${WS}/outside.txt` }],
      },
      {
        op: "noteAfter",
        targets: [target("a.txt"), { path: `${WS}/outside.txt`, file: `${WS}/outside.txt` }],
      },
      { op: "appendCheckpoint", session: "main", id: "cp1" },
      { op: "appendMessage", session: "main" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v2" },
      { op: "writeFile", path: `${WS}/outside.txt`, content: "out-v2" },
      { op: "noteBefore", targets: [target("n.txt")] },
      { op: "writeFile", path: `${WS}/n.txt`, content: "new" },
      { op: "noteAfter", targets: [target("n.txt")] },
      { op: "writeFile", path: `${WS}/n.txt`, content: "new-external" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code", keepNewFiles: true },
      { op: "deleteFile", path: `${STORE}/state.json` },
      { op: "restart" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "conversation" },
      { op: "applyRewind", force: false },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code", keepNewFiles: true },
      { op: "applyRewind", force: true },
      { op: "state" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v2-again" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "both" },
      { op: "applyRewind", force: true, derive: { id: "sess-derived", filePath: "<root>/sessions/sess-derived.jsonl" } },
      { op: "state" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "v3" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "both" },
      { op: "applyRewind", force: true, derive: "fail", deriveMessage: "derive boom" },
      { op: "state" },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "rewind.untracked-known",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 0, keepCheckpoints: 5 },
    sessions: { main: session() },
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "v1" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "appendCheckpoint", session: "main", id: "cp1" },
      { op: "appendMessage", session: "main" },
      { op: "writeFile", path: `${WS}/g.txt`, content: "ghost" },
      { op: "assignState", state: { "g.txt": sha("ghost") } },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code", keepNewFiles: true },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "rewind.errors",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 0, keepCheckpoints: 5 },
    sessions: { main: session() },
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "v1" },
      { op: "noteBefore", targets: [target("a.txt")] },
      { op: "noteAfter", targets: [target("a.txt")] },
      { op: "appendCheckpoint", session: "main", id: "cp-ref" },
      { op: "appendCheckpointOnly", session: "main", id: "cp-noref" },
      { op: "appendMessage", session: "main" },
      { op: "planRewind", session: "main", checkpointId: "cp-noref", mode: "code" },
      { op: "planRewind", session: "main", checkpointId: "cp-noref", mode: "conversation" },
      { op: "planRewind", session: "main", checkpointId: "missing", mode: "code" },
      { op: "setSessionCwd", session: "main", cwd: "<root>/other" },
      { op: "planRewind", session: "main", checkpointId: "cp-ref", mode: "code" },
      { op: "setSessionCwd", session: "main", cwd: WS },
      { op: "deleteFile", path: `${STORE}/index/cp-ref.json` },
      { op: "planRewind", session: "main", checkpointId: "cp-ref", mode: "code" },
      { op: "planUndo", session: "main" },
      { op: "appendRewind", session: "main", journal: "rw-missing", checkpointId: "cp-ref", mode: "code", fileCount: 1 },
      { op: "planUndo", session: "main" },
      { op: "findUndoable", session: "main" },
      { op: "appendRewind", session: "main", journal: "rw-mismatch", checkpointId: "cp-ref", mode: "code", fileCount: 2 },
      {
        op: "writeFile",
        path: `${STORE}/journal/rw-mismatch.json`,
        content: JSON.stringify({
          version: 1,
          rewindId: "rw-something-else",
          createdAt: "2026-01-02T05:44:05.000Z",
          mode: "code",
          checkpointId: "cp-ref",
          sourceSessionId: "sess-main",
          sourceFilePath: "sessions/sess-main.jsonl",
          files: [],
        }),
      },
      { op: "findUndoable", session: "main" },
      { op: "planUndo", session: "main" },
      { op: "planUndo", session: "main", rewindId: "rw-other" },
    ],
  },

  // -------------------------------------------------------------------------
  {
    name: "rewind.bad-blob",
    clockMs: CLOCK,
    store: { dir: STORE, cwd: WS, gcInterval: 0, keepCheckpoints: 5 },
    sessions: { main: session() },
    steps: [
      { op: "writeFile", path: `${WS}/a.txt`, content: "a1" },
      { op: "writeFile", path: `${WS}/b.txt`, content: "b1" },
      { op: "noteBefore", targets: [target("a.txt"), target("b.txt")] },
      { op: "noteAfter", targets: [target("a.txt"), target("b.txt")] },
      { op: "appendCheckpoint", session: "main", id: "cp1" },
      { op: "appendMessage", session: "main" },
      { op: "writeFile", path: `${WS}/a.txt`, content: "a2" },
      { op: "writeFile", path: `${WS}/b.txt`, content: "b2" },
      { op: "noteBefore", targets: [target("a.txt"), target("b.txt")] },
      { op: "noteAfter", targets: [target("a.txt"), target("b.txt")] },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code" },
      { op: "deleteFile", path: `${STORE}/blobs/${sha("b1").slice(0, 2)}/${sha("b1")}` },
      { op: "applyRewind", force: true },
      { op: "state" },
      { op: "planRewind", session: "main", checkpointId: "cp1", mode: "code" },
      { op: "readBlob", sha: sha("b1") },
      { op: "readBlob", sha: sha("b2") },
    ],
  },
];

function journalFixture(storeDir, name, { mtime, before, after }) {
  const content = JSON.stringify({
    version: 1,
    rewindId: name,
    createdAt: "2026-01-02T05:44:05.000Z",
    mode: "code",
    checkpointId: "cp1",
    sourceSessionId: "sess-main",
    sourceFilePath: "sessions/sess-main.jsonl",
    files: [{ path: "x.txt", before, after }],
  });
  return [
    { op: "writeFile", path: `${storeDir}/journal/${name}.json`, content },
    { op: "setMtime", path: `${storeDir}/journal/${name}.json`, ms: mtime },
  ];
}

// ---------------------------------------------------------------------------
// Node 执行器
// ---------------------------------------------------------------------------

class Outcome {
  constructor(kind, value) {
    this.kind = kind;
    this.value = value;
  }

  toJSON() {
    if (this.kind === "none") return { ok: true };
    return { ok: true, [this.kind]: this.value };
  }
}

const NONE = new Outcome("none");
const json = (value) => new Outcome("json", value);

function bytesOutcome(bytes) {
  return isUtf8(bytes)
    ? new Outcome("text", bytes.toString("utf8"))
    : new Outcome("base64", bytes.toString("base64"));
}

function makeSession(spec) {
  const entries = (spec.entries ?? []).map((entry) => ({ ...entry }));
  const messages = Array.from({ length: spec.messageCount ?? 0 }, () => ({ role: "user", content: "" }));
  return {
    id: spec.id,
    filePath: expand(spec.filePath),
    cwd: expand(spec.cwd),
    entries,
    messages,
    lastRewind: spec.lastRewind ? { ...spec.lastRewind } : null,
  };
}

function targetList(items) {
  return items.map((item) => ({ path: expand(item.path), file: expand(item.file) }));
}

async function journalIds(state) {
  try {
    const names = await readdir(path.join(state.storeOptions.dir, "journal"));
    return new Set(
      names
        .filter((name) => name.endsWith(".json"))
        .map((name) => name.slice(0, -5)),
    );
  } catch {
    return new Set();
  }
}

async function runCase(definition) {
  const root = await mkdtemp(path.join(tmpdir(), `meow-snapshot-${definition.name.replace(/[^a-z0-9.-]+/gi, "-")}-`));
  currentRoot = root;
  fakeNow = definition.clockMs;

  const storeOptions = {
    dir: expand(definition.store.dir),
    cwd: expand(definition.store.cwd),
  };
  if (definition.store.maxBlobBytes !== undefined) {
    storeOptions.maxBlobBytes = definition.store.maxBlobBytes;
  }
  if (definition.store.gcInterval !== undefined) {
    storeOptions.gcInterval = definition.store.gcInterval;
  }
  if (definition.store.keepCheckpoints !== undefined) {
    storeOptions.keepCheckpoints = definition.store.keepCheckpoints;
  }

  const sessions = {};
  for (const [name, spec] of Object.entries(definition.sessions ?? {})) {
    sessions[name] = makeSession(spec);
  }

  const state = {
    store: new SnapshotStore(storeOptions),
    storeOptions,
    lastPlan: null,
    lastJournal: null,
    lastApply: null,
    planIds: [],
    rewindIds: [],
  };

  const outcomes = [];
  for (const step of definition.steps) {
    const beforeJournals = step.op === "applyRewind" ? await journalIds(state) : null;
    outcomes.push(await runStep(state, sessions, step));
    if (beforeJournals) {
      for (const id of await journalIds(state)) {
        if (!beforeJournals.has(id) && !state.rewindIds.includes(id)) {
          state.rewindIds.push(id);
        }
      }
    }
  }

  const env = { planIds: state.planIds, rewindIds: state.rewindIds };

  // ---- 落 fixture ----
  const caseDir = path.join(fixturesDir, definition.name);
  await rm(caseDir, { recursive: true, force: true });
  const files = await walk(root);
  const listing = [];
  const storeDir = path.resolve(storeOptions.dir);
  for (const relative of files) {
    const absolute = path.join(root, relative);
    const bytes = await readFile(absolute);
    const jsonFile = isJsonFile(relative);
    const fixtureBytes = toPlaceholder(bytes, jsonFile);
    await writeFixtureFile(path.join(definition.name, "tree", relative), fixtureBytes);
    // 清单按占位符归一后的字节算：临时根目录长度不同，绝对路径的字节数会漂
    listing.push({
      path: relative,
      bytes: fixtureBytes.length,
      sha256: createHash("sha256").update(fixtureBytes).digest("hex"),
    });

    if (isInside(storeDir, absolute)) {
      const storeRelative = path.relative(storeDir, absolute).split(path.sep).join("/");
      if (storeRelative.startsWith("blobs/")) {
        const parts = storeRelative.split("/");
        if (parts.length === 3) {
          await writeFixtureFile(path.join(definition.name, "blobs", parts[2]), bytes);
        }
      } else if (storeRelative.startsWith("journal/")) {
        await writeFixtureFile(path.join(definition.name, "journal", path.basename(absolute)), fixtureBytes);
      }
    }
  }

  await writeFixtureFile(
    path.join(definition.name, "tree.json"),
    Buffer.from(`${JSON.stringify(listing, null, 2)}\n`),
  );
  await writeFixtureFile(
    path.join(definition.name, "expected.json"),
    Buffer.from(
      JSON.stringify({ steps: replaceRootDeep(outcomes.map((outcome) => outcome.toJSON())) }, null, 2) +
        String.fromCharCode(10),
    ),
  );

  await rm(root, { recursive: true, force: true });
  return { ...definition, env };
}

function isInside(parent, child) {
  const relative = path.relative(parent, child);
  return relative !== "" && !relative.startsWith("..") && !path.isAbsolute(relative);
}

async function runStep(state, sessions, step) {
  try {
    const value = await execute(state, sessions, step);
    return value ?? NONE;
  } catch (error) {
    const code = error instanceof RewindError ? error.code : (error.code ?? error.name ?? "Error");
    return {
      toJSON: () => ({ ok: false, code, message: error.message ?? String(error) }),
    };
  }
}

async function execute(state, sessions, step) {
  const sessionFor = (name) => {
    const found = sessions[name];
    if (!found) throw new Error(`unknown session ${name}`);
    return found;
  };

  switch (step.op) {
    case "writeFile": {
      const target = expand(step.path);
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, decodeContent(step));
      return NONE;
    }
    case "deleteFile": {
      await rm(expand(step.path), { force: true });
      return NONE;
    }
    case "setMtime": {
      const target = expand(step.path);
      const when = new Date(step.ms);
      await utimes(target, when, when);
      return NONE;
    }
    case "setClock": {
      fakeNow = step.ms;
      return NONE;
    }
    case "restart": {
      state.store = new SnapshotStore(state.storeOptions);
      return NONE;
    }
    case "noteBefore": {
      await state.store.noteBefore(targetList(step.targets));
      return NONE;
    }
    case "noteAfter": {
      await state.store.noteAfter(targetList(step.targets));
      return NONE;
    }
    case "checkpoint": {
      return json(await state.store.checkpoint(step.id));
    }
    case "appendCheckpoint": {
      const session = sessionFor(step.session);
      const reference = await state.store.checkpoint(step.id);
      session.entries.push({
        type: "checkpoint",
        id: step.id,
        timestamp: step.timestamp ?? new Date().toISOString(),
        ...(step.label ? { label: step.label } : {}),
        snapshot: reference,
      });
      return json(reference);
    }
    case "appendCheckpointOnly": {
      const session = sessionFor(step.session);
      session.entries.push({
        type: "checkpoint",
        id: step.id,
        timestamp: step.timestamp ?? new Date().toISOString(),
        ...(step.label ? { label: step.label } : {}),
      });
      return NONE;
    }
    case "appendMessage": {
      const session = sessionFor(step.session);
      session.entries.push({ type: "message" });
      session.messages.push({ role: "user", content: "" });
      return NONE;
    }
    case "appendEntry": {
      sessionFor(step.session).entries.push({ type: step.type });
      return NONE;
    }
    case "appendRewind": {
      const session = sessionFor(step.session);
      const trace = {
        journal: step.journal,
        checkpointId: step.checkpointId,
        mode: step.mode,
        timestamp: step.timestamp ?? new Date().toISOString(),
        fileCount: step.fileCount,
        ...(step.sourceSessionId ? { sourceSessionId: step.sourceSessionId } : {}),
      };
      session.entries.push({ type: "rewind", ...trace });
      session.lastRewind = trace;
      return NONE;
    }
    case "recordLastRewind": {
      const session = sessionFor(step.session);
      const trace = {
        journal: state.lastApply.rewindId,
        checkpointId: state.lastPlan.checkpoint.id,
        mode: state.lastPlan.mode,
        timestamp: new Date().toISOString(),
        fileCount: state.lastApply.applied + state.lastApply.deleted,
        sourceSessionId: session.id,
      };
      session.entries.push({ type: "rewind", ...trace });
      session.lastRewind = trace;
      return NONE;
    }
    case "gc": {
      await state.store.gc(step.keep === undefined ? {} : { keepCheckpoints: step.keep });
      return NONE;
    }
    case "ensureState": {
      await state.store.ensureState();
      return json(state.store.stateSnapshot());
    }
    case "assignState": {
      state.store.assignState(step.state);
      return NONE;
    }
    case "state": {
      return json(state.store.stateSnapshot());
    }
    case "readIndex": {
      return json(await state.store.readIndexFile(step.file));
    }
    case "readBlob": {
      const bytes = await state.store.readBlob(step.sha);
      return bytes === null ? json(null) : bytesOutcome(bytes);
    }
    case "ensureBlob": {
      return json(await state.store.ensureBlob(decodeContent(step)));
    }
    case "journalFile": {
      return json(state.store.journalFile(step.name));
    }
    case "hashFile": {
      const observed = await hashFileBytes(expand(step.path));
      if (!observed) return json(null);
      return json({ sha: observed.sha, bytes: observed.bytes?.length ?? null });
    }
    case "buildTarget": {
      return json(buildTarget(step.index, step.base));
    }
    case "isTracked": {
      return json(state.store.isTracked(step.path));
    }
    case "forget": {
      state.store.forget(step.path);
      return NONE;
    }
    case "setSessionCwd": {
      sessionFor(step.session).cwd = expand(step.cwd);
      return NONE;
    }
    case "planRewind": {
      const plan = await planRewind({
        session: sessionFor(step.session),
        checkpointId: step.checkpointId,
        mode: step.mode,
        store: state.store,
        keepNewFiles: step.keepNewFiles === true,
      });
      state.lastPlan = plan;
      state.planIds.push(plan.planId);
      return json(plan);
    }
    case "applyRewind": {
      const derive =
        step.derive === undefined
          ? undefined
          : async () => {
              if (step.derive === "fail") throw new Error(step.deriveMessage ?? "derive boom");
              return { id: step.derive.id, filePath: expand(step.derive.filePath) };
            };
      const result = await applyRewind({
        session: sessionFor(step.session ?? "main"),
        plan: state.lastPlan,
        store: state.store,
        force: step.force === true,
        derive: derive ?? (async () => {
          throw new Error("unused derive");
        }),
      });
      state.lastApply = result;
      return json(result);
    }
    case "planUndo": {
      const session = sessionFor(step.session);
      const plan = await planUndo(session, state.store, step.rewindId);
      state.lastPlan = plan.plan;
      state.lastJournal = plan.journal;
      state.planIds.push(plan.plan.planId);
      return json({ plan: plan.plan, undoable: await findUndoable(session, state.store) });
    }
    case "applyUndo": {
      const result = await applyUndo({
        session: sessionFor(step.session ?? "main"),
        plan: state.lastPlan,
        journal: state.lastJournal,
        store: state.store,
        force: step.force === true,
      });
      return json(result);
    }
    case "findUndoable": {
      return json(await findUndoable(sessionFor(step.session), state.store));
    }
    default:
      throw new Error(`unknown op ${step.op}`);
  }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

const [, , command, filter] = process.argv;
if (command !== "record") {
  process.stderr.write("usage: node scripts/rust-snapshot-contract.mjs record [name-filter]\n");
  process.exit(1);
}

const selected = filter ? cases.filter((item) => item.name.includes(filter)) : cases;
if (!selected.length) {
  process.stderr.write(`no case matches ${filter}\n`);
  process.exit(1);
}

await mkdir(fixturesDir, { recursive: true });
const recorded = [];
for (const definition of selected) {
  const result = await runCase(definition);
  recorded.push(result);
  process.stdout.write(`recorded ${result.name} (${result.steps.length} steps)\n`);
}

const previous = filter
  ? (() => {
      try {
        return JSON.parse(readFileSync(path.join(fixturesDir, "cases.json"), "utf8")).cases ?? [];
      } catch {
        return [];
      }
    })()
  : [];
const merged = new Map([...previous, ...recorded].map((item) => [item.name, item]));
await writeFixtureFile(
  "cases.json",
  Buffer.from(`${JSON.stringify({ cases: [...merged.values()] }, null, 2)}\n`),
);
process.stdout.write(`wrote ${path.join(fixturesDir, "cases.json")}\n`);
