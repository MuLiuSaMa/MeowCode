#!/usr/bin/env node
/**
 * 补丁解析与文本编辑的契约 fixtures（`meowcode-rs/fixtures/patch/`）。
 *
 *   node scripts/rust-patch-contract.mjs record   用 Node 的 patch / edit-content / multi-edit 跑矩阵
 *   node scripts/rust-patch-contract.mjs check    重跑并与已落盘的 fixtures 比对
 *
 * 两档：
 * - 纯函数档（pure.json）：直接录返回值 / 抛错（message + 是否 PatchError）；
 * - 文件档（files.json）：每个用例在**独立临时目录**里造真实文件，跑完再录「返回值 + 请求之后的
 *   整棵文件树与文件字节」。Rust 侧重放同一棵树并逐字节比对。
 *
 * 大内容不整块落盘：超过 8 KiB 的字符串换成 `{ $text: { length, sha256 } }`，
 * 文件树里的文件超过 64 KiB 只留 size + sha256（两者都是逐字节口径，不是抽样）。
 */
import { createHash } from "node:crypto";
import { mkdir, mkdtemp, readFile, readdir, realpath, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "patch");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const patchModule = await load("dist/agent/patch.js");
const editModule = await load("dist/agent/edit-content.js");
const multiEditModule = await load("dist/agent/multi-edit.js");

const { parsePatch, patchPaths, planPatch, applyPatch, PatchError } = patchModule;
const {
  MAX_TEXT_BYTES,
  detectLineEnding,
  forceLineEnding,
  withBom,
  locateAll,
  applyTextEdit,
  lineOfOffset,
  looksBinary,
  decodeUtf8Strict,
  shapeForWrite,
  readTextFile,
} = editModule;
const { readMultiEditGroups, multiEditPaths } = multiEditModule;

// ---------------------------------------------------------------------------
// 公共工具
// ---------------------------------------------------------------------------

const sha256 = (buffer) => createHash("sha256").update(buffer).digest("hex");
const b64 = (buffer) => Buffer.from(buffer).toString("base64");

/** 超过 8 KiB 的字符串换成摘要：契约要逐字节比，但不该把 4MB 文本塞进 JSON。 */
const SHRINK_LIMIT = 8192;
function shrink(value) {
  if (typeof value === "string") {
    if (value.length <= SHRINK_LIMIT) return value;
    return {
      $text: { length: value.length, sha256: sha256(Buffer.from(value, "utf8")) },
    };
  }
  if (Array.isArray(value)) return value.map(shrink);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = shrink(item);
    return out;
  }
  return value;
}

/** 调一个可能抛错的函数，统一成 `{ result }` / `{ error: { message, patchError } }`。 */
function capture(run) {
  try {
    return { result: shrink(run()) };
  } catch (error) {
    return {
      error: {
        message: String(error?.message ?? error),
        patchError: error instanceof PatchError,
      },
    };
  }
}

async function captureAsync(run) {
  try {
    return { result: shrink(await run()) };
  } catch (error) {
    return {
      error: {
        message: String(error?.message ?? error),
        patchError: error instanceof PatchError,
      },
    };
  }
}

// ---------------------------------------------------------------------------
// 纯函数档：输入矩阵
// ---------------------------------------------------------------------------

const PATCH_TEXTS = [
  // 最小 update
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-old\n+new\n*** End Patch\n",
  // 没有 End Patch（尾部省略）
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-old\n+new\n",
  // CRLF 补丁文本
  "*** Begin Patch\r\n*** Update File: a.ts\r\n@@\r\n-old\r\n+new\r\n*** End Patch\r\n",
  // 头部行尾空白
  "*** Begin Patch   \n*** Update File:  a.ts  \n@@   \n-old\n+new\n*** End Patch\n",
  // 上下文行 + 增删
  "*** Begin Patch\n*** Update File: a.ts\n@@\n ctx1\n-removed\n+added\n ctx2\n*** End Patch\n",
  // 空上下文行（trimmed === ""）
  "*** Begin Patch\n*** Update File: a.ts\n@@\n\n-old\n+new\n\n*** End Patch\n",
  // 无前缀行按上下文对待
  "*** Begin Patch\n*** Update File: a.ts\n@@\nctx\n+x\n*** End Patch\n",
  // 多个 hunk
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-a\n+b\n@@\n-c\n+d\n*** End Patch\n",
  // 多个文件段
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-a\n+b\n*** Add File: b.ts\n+hello\n*** Delete File: c.ts\n*** End Patch\n",
  // add 段
  "*** Begin Patch\n*** Add File: new.txt\n+line1\n+line2\n*** End Patch\n",
  // add 段里的空行
  "*** Begin Patch\n*** Add File: new.txt\n+line1\n\n+line3\n*** End Patch\n",
  // add 段里的空 add（没有任何 + 行）
  "*** Begin Patch\n*** Add File: empty.txt\n*** End Patch\n",
  // delete 段
  "*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch\n",
  // delete 段带空行
  "*** Begin Patch\n*** Delete File: gone.txt\n\n*** End Patch\n",
  // hunk 头带坐标
  "*** Begin Patch\n*** Update File: a.ts\n@@ -1,3 +1,3 @@\n-a\n+b\n*** End Patch\n",
  // 两个 hunk 头之间没有内容
  "*** Begin Patch\n*** Update File: a.ts\n@@\n@@\n-a\n+b\n*** End Patch\n",
  // 段与段之间的空行
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-a\n+b\n\n*** Add File: b.ts\n+x\n*** End Patch\n",
  // 段之前的空行
  "\n\n*** Begin Patch\n*** Update File: a.ts\n@@\n-a\n+b\n*** End Patch\n",
  // End Patch 之后的内容被忽略
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-a\n+b\n*** End Patch\nnoise\n*** Update File: z.ts\n@@\n-q\n+r\n",
  // 嵌套 Begin
  "*** Begin Patch\n*** Begin Patch\n*** End Patch\n",
  // 缺 Begin
  "*** Update File: a.ts\n@@\n-a\n+b\n*** End Patch\n",
  // 空补丁
  "*** Begin Patch\n*** End Patch\n",
  // 只有 Begin
  "*** Begin Patch\n",
  // 完全没有内容
  "",
  // 文件段之外的非空行
  "*** Begin Patch\nhello world\n*** End Patch\n",
  // 文件段之外的超长行（截断到 80 码元）
  `*** Begin Patch\n${"x".repeat(200)}\n*** End Patch\n`,
  // 文件段之外的超长行含 emoji（截断落在码元边界上）
  `*** Begin Patch\n${"😀".repeat(60)}\n*** End Patch\n`,
  // update 段没有 hunk
  "*** Begin Patch\n*** Update File: a.ts\n*** End Patch\n",
  // update 段只有 hunk 头没有内容
  "*** Begin Patch\n*** Update File: a.ts\n@@\n*** End Patch\n",
  // hunk 行出现在 @@ 之前
  "*** Begin Patch\n*** Update File: a.ts\n-a\n+b\n*** End Patch\n",
  // hunk 头之前的空行被忽略
  "*** Begin Patch\n*** Update File: a.ts\n\n@@\n-a\n+b\n*** End Patch\n",
  // add 段的行没有 + 前缀
  "*** Begin Patch\n*** Add File: a.ts\nnope\n*** End Patch\n",
  // delete 段里塞了 hunk
  "*** Begin Patch\n*** Delete File: a.ts\n@@\n-a\n*** End Patch\n",
  // 路径带空格
  "*** Begin Patch\n*** Update File:   spaced name.ts   \n@@\n-a\n+b\n*** End Patch\n",
  // 路径含中文与 emoji
  "*** Begin Patch\n*** Update File: 目录/文件😀.ts\n@@\n-a\n+b\n*** End Patch\n",
  // 只有 + 行（没有上下文也没有 - 行）
  "*** Begin Patch\n*** Update File: a.ts\n@@\n+only\n*** End Patch\n",
  // 只有 - 行
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-only\n*** End Patch\n",
  // 只有上下文行
  "*** Begin Patch\n*** Update File: a.ts\n@@\n ctx\n*** End Patch\n",
  // 前缀是制表符的行（不是空格 → 走宽松上下文）
  "*** Begin Patch\n*** Update File: a.ts\n@@\n\tctx\n*** End Patch\n",
  // 空白上下文行（只含空格）
  "*** Begin Patch\n*** Update File: a.ts\n@@\n   \n-a\n+b\n*** End Patch\n",
  // 尾部没有换行的补丁
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-a\n+b\n*** End Patch",
  // 三个文件段
  "*** Begin Patch\n*** Add File: a\n+1\n*** Add File: b\n+2\n*** Delete File: c\n*** End Patch\n",
  // 同名段出现两次
  "*** Begin Patch\n*** Update File: a.ts\n@@\n-1\n+2\n*** Update File: a.ts\n@@\n-3\n+4\n*** End Patch\n",
];

const CONTENTS = [
  "",
  "a",
  "let a = 1;\nlet b = 2;\n",
  "let a = 1;\r\nlet b = 2;\r\n",
  "    const x = 1;   \n    const y = 2;\n",
  "1: alpha\n2: beta\n3: gamma\n",
  "say \u201Chi\u201D and \u2018bye\u2019 \u2014 ok\u2026\n",
  "\u{1F600}\n\u{1F600}\u{1F600}\n\u4E2D\u{1F600}\u6587\n",
  "a \na \na \n",
  "x\nx\nx\n",
  "line one\nline two\nline three",
  "a\rb\rc",
  "  \n\t\n",
  "abc\r\nabc\r\n",
  "tab\there\nspace here\n",
  "\u4F60\u597D\n\u4E16\u754C\n",
];

const NEEDLES = [
  "",
  "a",
  "let a = 1;",
  "let a = 1;\nlet b = 2;",
  "let a = 1;\r\nlet b = 2;",
  "let a = 1;\nlet b = 2;\n",
  "const x = 1;",
  "    const x = 1;   ",
  "alpha\nbeta",
  "2: beta\n3: gamma",
  'say "hi" and \'bye\' - ok...',
  "\u{1F600}",
  "\u{1F600}\n\u{1F600}\u{1F600}",
  "a\na",
  "x",
  "x\nx",
  "line two\nline three",
  "line two\nline three\n",
  "a\rb",
  "\n",
  "  \n\t",
  "tab\there",
  "\u4E16\u754C",
  "1: alpha",
  "   alpha",
  "abc",
  "abc\r\nabc",
  "  ",
  " ",
];

const NEW_STRINGS = ["", "X", "Y\nZ", "Y\r\nZ", "  indented", "\u4E2D\u6587", "a\nb\n"];

const BUFFERS = [
  Buffer.from("", "utf8"),
  Buffer.from("plain text", "utf8"),
  Buffer.from("a\u0000b", "utf8"),
  Buffer.from("\uFEFFwith bom", "utf8"),
  Buffer.from("中文😀", "utf8"),
  Buffer.from([0x61, 0xff, 0x62]),
  Buffer.from([0xe4, 0xb8]),
  Buffer.from([0xed, 0xa0, 0x80]),
  Buffer.from([0xc3, 0x28]),
  Buffer.from([0xf0, 0x28, 0x8c, 0xbc]),
  Buffer.from([0xc0, 0x80]),
  Buffer.from([0xf8, 0x88, 0x80, 0x80, 0x80]),
  Buffer.from([0x61, 0xc3]),
  Buffer.concat([Buffer.alloc(4095, 0x61), Buffer.from([0x00]), Buffer.alloc(100, 0x61)]),
  Buffer.concat([Buffer.alloc(4096, 0x61), Buffer.from([0x00]), Buffer.alloc(100, 0x61)]),
  Buffer.alloc(5000, 0x61),
];

const TEXT_FILES = [
  null,
  { bom: false, ending: "\n", content: "a\nb\n", oversized: false, size: 4 },
  { bom: true, ending: "\n", content: "a\nb\n", oversized: false, size: 7 },
  { bom: false, ending: "\r\n", content: "a\r\nb\r\n", oversized: false, size: 6 },
  { bom: true, ending: "\r\n", content: "a\r\nb\r\n", oversized: false, size: 9 },
  { bom: false, ending: "\n", content: "", oversized: false, size: 0 },
  { bom: true, ending: "\n", content: "", oversized: false, size: 3 },
  { bom: false, ending: "\n", content: "x", oversized: true, size: 4194305 },
];

const MULTI_EDIT_INPUTS = [
  null,
  undefined,
  {},
  { edits: [] },
  { edits: "nope" },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y" }] },
  { path: "  a.ts  ", edits: [{ oldString: "x", newString: "y" }] },
  { path: "", edits: [{ oldString: "x", newString: "y" }] },
  { path: 5, edits: [{ oldString: "x", newString: "y" }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y" }, { oldString: "z", newString: "w" }] },
  {
    edits: [
      { path: "b.ts", oldString: "1", newString: "2" },
      { path: "a.ts", oldString: "3", newString: "4" },
      { path: "b.ts", oldString: "5", newString: "6" },
    ],
  },
  { path: "a.ts", edits: [{ path: "b.ts", oldString: "x", newString: "y" }] },
  { edits: [{ oldString: "x", newString: "y" }] },
  { path: "a.ts", edits: [{ newString: "y" }] },
  { path: "a.ts", edits: [{ oldString: "", newString: "y" }] },
  { path: "a.ts", edits: [{ oldString: 0, newString: 1 }] },
  { path: "a.ts", edits: [{ oldString: "x" }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: null }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y", replaceAll: true }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y", replaceAll: "false" }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y", replaceAll: 0 }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y", replaceAll: "" }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y", replaceAll: [] }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y", replaceAll: null }] },
  { path: "a.ts", edits: [{ oldString: 1.5, newString: [1, null, 2] }] },
  { path: "a.ts", edits: [{ oldString: { a: 1 }, newString: "y" }] },
  { path: "a.ts", edits: [null] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y" }, null] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y" }, { path: "", oldString: "z" }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y" }, { oldString: "", newString: "z" }] },
  { path: true, edits: [{ oldString: "x", newString: "y" }] },
  { path: "a.ts", edits: [{ oldString: "x", newString: "y" }, { path: "a.ts", oldString: "z", newString: "w" }] },
  "not an object",
  0,
  [1, 2, 3],
];

const LEVEL_NAMES = [
  "exact",
  "line-ending",
  "line-number-prefix",
  "rstrip",
  "trim",
  "unicode",
];

function buildPureCases() {
  const cases = [];

  for (let textIndex = 0; textIndex < PATCH_TEXTS.length; textIndex += 1) {
    cases.push({ op: "parsePatch", textIndex, ...capture(() => parsePatch(PATCH_TEXTS[textIndex])) });
    cases.push({ op: "patchPaths", textIndex, ...capture(() => patchPaths(PATCH_TEXTS[textIndex])) });
  }

  for (let contentIndex = 0; contentIndex < CONTENTS.length; contentIndex += 1) {
    const content = CONTENTS[contentIndex];
    cases.push({ op: "detectLineEnding", contentIndex, ...capture(() => detectLineEnding(content)) });
    for (const ending of ["\n", "\r\n"]) {
      cases.push({
        op: "forceLineEnding",
        contentIndex,
        ending,
        ...capture(() => forceLineEnding(content, ending)),
      });
    }
    for (const bom of [false, true]) {
      cases.push({ op: "withBom", contentIndex, bom, ...capture(() => withBom(content, bom)) });
    }
    for (const offset of [0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 1000, -3, 1.5, 2.5]) {
      cases.push({
        op: "lineOfOffset",
        contentIndex,
        offset,
        ...capture(() => lineOfOffset(content, offset)),
      });
    }
    for (const existingIndex of [0, 1, 2, 3, 4, 5, 6, 7]) {
      cases.push({
        op: "shapeForWrite",
        contentIndex,
        existingIndex,
        ...capture(() => shapeForWrite(content, TEXT_FILES[existingIndex] ?? undefined)),
      });
    }
    for (let needleIndex = 0; needleIndex < NEEDLES.length; needleIndex += 1) {
      cases.push({
        op: "locateAll",
        contentIndex,
        needleIndex,
        levels: null,
        limit: null,
        ...capture(() => locateAll(content, NEEDLES[needleIndex])),
      });
      cases.push({
        op: "applyTextEdit",
        contentIndex,
        needleIndex,
        newIndex: needleIndex % NEW_STRINGS.length,
        replaceAll: false,
        ...capture(() =>
          applyTextEdit(content, NEEDLES[needleIndex], NEW_STRINGS[needleIndex % NEW_STRINGS.length]),
        ),
      });
    }
  }

  // 显式 levels / limit：默认层级顺序之外的口径
  const OPTION_CASES = [
    { contentIndex: 2, needleIndex: 3, levels: ["exact"], limit: 2 },
    { contentIndex: 2, needleIndex: 3, levels: ["line-ending"], limit: 2 },
    { contentIndex: 2, needleIndex: 3, levels: ["exact", "line-ending"], limit: 2 },
    { contentIndex: 2, needleIndex: 3, levels: ["line-ending", "exact"], limit: 2 },
    { contentIndex: 4, needleIndex: 6, levels: ["exact"], limit: 2 },
    { contentIndex: 4, needleIndex: 6, levels: ["rstrip"], limit: 2 },
    { contentIndex: 4, needleIndex: 6, levels: ["trim"], limit: 2 },
    { contentIndex: 4, needleIndex: 6, levels: ["line-number-prefix", "rstrip", "trim"], limit: 2 },
    { contentIndex: 5, needleIndex: 23, levels: ["line-number-prefix"], limit: 2 },
    { contentIndex: 5, needleIndex: 8, levels: ["line-number-prefix"], limit: 2 },
    { contentIndex: 6, needleIndex: 10, levels: ["unicode"], limit: 2 },
    { contentIndex: 6, needleIndex: 10, levels: ["exact", "unicode"], limit: 2 },
    { contentIndex: 9, needleIndex: 14, levels: ["exact"], limit: 0 },
    { contentIndex: 9, needleIndex: 14, levels: ["exact"], limit: 1 },
    { contentIndex: 9, needleIndex: 14, levels: ["exact"], limit: 2 },
    { contentIndex: 9, needleIndex: 14, levels: ["exact"], limit: 5 },
    { contentIndex: 9, needleIndex: 15, levels: ["exact"], limit: 5 },
    { contentIndex: 8, needleIndex: 13, levels: ["line-number-prefix"], limit: 5 },
    { contentIndex: 8, needleIndex: 13, levels: ["rstrip", "line-number-prefix"], limit: 5 },
    { contentIndex: 2, needleIndex: 3, levels: [], limit: 2 },
    { contentIndex: 2, needleIndex: 3, levels: null, limit: 0 },
    { contentIndex: 2, needleIndex: 3, levels: null, limit: 1 },
    { contentIndex: 2, needleIndex: 3, levels: null, limit: 100 },
    { contentIndex: 7, needleIndex: 11, levels: null, limit: 2 },
    { contentIndex: 7, needleIndex: 12, levels: null, limit: 2 },
    { contentIndex: 15, needleIndex: 22, levels: null, limit: 2 },
  ];
  for (const option of OPTION_CASES) {
    cases.push({
      op: "locateAll",
      ...option,
      ...capture(() =>
        locateAll(CONTENTS[option.contentIndex], NEEDLES[option.needleIndex], {
          ...(option.levels === null ? {} : { levels: option.levels }),
          ...(option.limit === null ? {} : { limit: option.limit }),
        }),
      ),
    });
  }

  // replaceAll=true：命中数与重叠窗口的真实行为
  const REPLACE_ALL_CASES = [
    [9, 14],
    [9, 15],
    [8, 13],
    [8, 1],
    [13, 25],
    [13, 26],
    [2, 2],
    [3, 2],
    [0, 1],
    [1, 1],
    [8, 20],
    [7, 11],
    [6, 10],
    [4, 6],
    [5, 23],
    [11, 18],
  ];
  for (const [contentIndex, needleIndex] of REPLACE_ALL_CASES) {
    for (let newIndex = 0; newIndex < NEW_STRINGS.length; newIndex += 1) {
      cases.push({
        op: "applyTextEdit",
        contentIndex,
        needleIndex,
        newIndex,
        replaceAll: true,
        ...capture(() =>
          applyTextEdit(CONTENTS[contentIndex], NEEDLES[needleIndex], NEW_STRINGS[newIndex], {
            replaceAll: true,
          }),
        ),
      });
    }
  }

  for (let bufferIndex = 0; bufferIndex < BUFFERS.length; bufferIndex += 1) {
    cases.push({
      op: "looksBinary",
      bufferIndex,
      ...capture(() => looksBinary(BUFFERS[bufferIndex])),
    });
    cases.push({
      op: "decodeUtf8Strict",
      bufferIndex,
      ...capture(() => decodeUtf8Strict(BUFFERS[bufferIndex])),
    });
  }

  for (let inputIndex = 0; inputIndex < MULTI_EDIT_INPUTS.length; inputIndex += 1) {
    cases.push({
      op: "readMultiEditGroups",
      inputIndex,
      ...capture(() => readMultiEditGroups(MULTI_EDIT_INPUTS[inputIndex])),
    });
    cases.push({
      op: "multiEditPaths",
      inputIndex,
      ...capture(() => multiEditPaths(MULTI_EDIT_INPUTS[inputIndex])),
    });
  }

  for (const level of LEVEL_NAMES) {
    cases.push({ op: "levelLabel", level, result: editModule.LEVEL_LABEL[level] });
  }
  cases.push({ op: "maxTextBytes", result: MAX_TEXT_BYTES });

  return cases;
}

// ---------------------------------------------------------------------------
// 文件档
// ---------------------------------------------------------------------------

const file = (filePath, data) => ({ path: filePath, type: "file", bytes: { kind: "b64", data: b64(data) } });
const dir = (dirPath) => ({ path: dirPath, type: "dir" });
const fill = (filePath, byte, count) => ({
  path: filePath,
  type: "file",
  bytes: { kind: "fill", byte, count },
});
const fillTail = (filePath, byte, count, tail) => ({
  path: filePath,
  type: "file",
  bytes: { kind: "fillTail", byte, count, tail: b64(tail) },
});

const MAX = MAX_TEXT_BYTES;
const utf8 = (text) => Buffer.from(text, "utf8");

/** 每个用例：{ name, op, tree, args }。 */
function buildFileCases() {
  const cases = [];

  const read = (name, tree, filePath, headOnly = false) =>
    cases.push({ name, op: "readTextFile", tree, args: { path: filePath, headOnly } });
  const plan = (name, tree, patchText, allowOutsideWorkspace = false) =>
    cases.push({ name, op: "planPatch", tree, args: { patchText, allowOutsideWorkspace } });
  const apply = (name, tree, patchText, allowOutsideWorkspace = false) =>
    cases.push({ name, op: "applyPatch", tree, args: { patchText, allowOutsideWorkspace } });

  // ---- readTextFile -------------------------------------------------------
  read("read/lf", [file("ws/a.txt", utf8("a\nb\nc\n"))], "ws/a.txt");
  read("read/lf-head", [file("ws/a.txt", utf8("a\nb\nc\n"))], "ws/a.txt", true);
  read("read/crlf", [file("ws/a.txt", utf8("a\r\nb\r\n"))], "ws/a.txt");
  read("read/bom-lf", [file("ws/a.txt", utf8("\uFEFFa\nb"))], "ws/a.txt");
  read("read/bom-crlf", [file("ws/a.txt", utf8("\uFEFFa\r\nb\r\n"))], "ws/a.txt");
  read("read/bom-only", [file("ws/a.txt", utf8("\uFEFF"))], "ws/a.txt");
  read("read/bom-twice", [file("ws/a.txt", utf8("\uFEFF\uFEFFa"))], "ws/a.txt");
  read("read/empty", [file("ws/a.txt", utf8(""))], "ws/a.txt");
  read("read/empty-head", [file("ws/a.txt", utf8(""))], "ws/a.txt", true);
  read("read/newline-only", [file("ws/a.txt", utf8("\n"))], "ws/a.txt");
  read("read/crlf-only", [file("ws/a.txt", utf8("\r\n"))], "ws/a.txt");
  read("read/mixed", [file("ws/a.txt", utf8("a\r\nb\nc\r\n"))], "ws/a.txt");
  read("read/cr-only", [file("ws/a.txt", utf8("a\rb\r"))], "ws/a.txt");
  read("read/trailing-space", [file("ws/a.txt", utf8("a  \n\tb\t\n"))], "ws/a.txt");
  read("read/multibyte", [file("ws/a.txt", utf8("中文😀\n"))], "ws/a.txt");
  read("read/exact-max", [fill("ws/big.bin", 0x61, MAX)], "ws/big.bin");
  read("read/exact-max-head", [fill("ws/big.bin", 0x61, MAX)], "ws/big.bin", true);
  read("read/max-plus-1", [fill("ws/big.bin", 0x61, MAX + 1)], "ws/big.bin");
  read("read/max-plus-1-head", [fill("ws/big.bin", 0x61, MAX + 1)], "ws/big.bin", true);
  read("read/max-plus-2-head", [fill("ws/big.bin", 0x61, MAX + 2)], "ws/big.bin", true);
  read("read/max-plus-9-head", [fill("ws/big.bin", 0x61, MAX + 9)], "ws/big.bin", true);
  read(
    "read/max-minus-2-with-bom",
    [fillTail("ws/big.bin", 0x61, MAX - 2, utf8("\uFEFF"))],
    "ws/big.bin",
  );
  read(
    "read/max-minus-2-with-bom-head",
    [fillTail("ws/big.bin", 0x61, MAX - 2, utf8("\uFEFF"))],
    "ws/big.bin",
    true,
  );
  read("read/nul-in-window", [file("ws/a.bin", utf8("abc\u0000def"))], "ws/a.bin");
  read(
    "read/nul-at-4095",
    [file("ws/a.bin", Buffer.concat([Buffer.alloc(4095, 0x61), Buffer.from([0]), Buffer.alloc(100, 0x61)]))],
    "ws/a.bin",
  );
  read(
    "read/nul-at-4096",
    [file("ws/a.bin", Buffer.concat([Buffer.alloc(4096, 0x61), Buffer.from([0]), Buffer.alloc(100, 0x61)]))],
    "ws/a.bin",
  );
  read(
    "read/nul-at-4096-head",
    [fillTail("ws/big.bin", 0x61, MAX + 100, Buffer.from([0x00]))],
    "ws/big.bin",
    true,
  );
  read("read/invalid-utf8", [file("ws/a.bin", Buffer.from([0x61, 0xff, 0x62]))], "ws/a.bin");
  read("read/truncated-utf8", [file("ws/a.bin", Buffer.from([0xe4, 0xb8]))], "ws/a.bin");
  read("read/surrogate-bytes", [file("ws/a.bin", Buffer.from([0xed, 0xa0, 0x80]))], "ws/a.bin");
  read("read/overlong", [file("ws/a.bin", Buffer.from([0xc0, 0x80]))], "ws/a.bin");
  read(
    "read/cut-multibyte-head",
    [fillTail("ws/big.bin", 0x61, MAX, utf8("中"))],
    "ws/big.bin",
    true,
  );
  read("read/cut-multibyte-full", [fillTail("ws/big.bin", 0x61, MAX, utf8("中"))], "ws/big.bin");
  read("read/missing", [dir("ws")], "ws/nope.txt");
  read("read/missing-head", [dir("ws")], "ws/nope.txt", true);
  read("read/directory", [dir("ws/sub")], "ws/sub");
  read("read/directory-head", [dir("ws/sub")], "ws/sub", true);
  read("read/nested", [dir("ws"), dir("ws/sub"), file("ws/sub/a.txt", utf8("deep\n"))], "ws/sub/a.txt");
  read("read/root-file", [file("root.txt", utf8("root\n"))], "root.txt");

  // ---- planPatch ----------------------------------------------------------
  const updateA = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** End Patch\n";
  plan("plan/update-lf", [file("ws/a.txt", utf8("one\ntwo\n"))], updateA);
  plan("plan/update-crlf", [file("ws/a.txt", utf8("one\r\ntwo\r\n"))], updateA);
  plan("plan/update-bom", [file("ws/a.txt", utf8("\uFEFFone\ntwo\n"))], updateA);
  plan("plan/update-no-trailing-newline", [file("ws/a.txt", utf8("one\ntwo"))], updateA);
  // 空文件的 lines 是 [""]：空上下文行才匹配得上
  plan(
    "plan/update-empty",
    [file("ws/a.txt", utf8(""))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n\n+x\n*** End Patch\n",
  );
  plan(
    "plan/update-loose-rstrip",
    [file("ws/a.txt", utf8("one   \ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  plan(
    "plan/update-loose-trim",
    [file("ws/a.txt", utf8("    one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  plan(
    "plan/update-two-hunks",
    [file("ws/a.txt", utf8("a\nb\nc\nd\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-a\n+A\n@@\n-d\n+D\n*** End Patch\n",
  );
  plan(
    "plan/update-duplicate-context",
    [file("ws/a.txt", utf8("x\nx\nx\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-x\n+A\n@@\n-x\n+B\n*** End Patch\n",
  );
  plan(
    "plan/update-insert-only",
    [file("ws/a.txt", utf8("a\nb\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n a\n+inserted\n*** End Patch\n",
  );
  plan(
    "plan/update-blank-context",
    [file("ws/a.txt", utf8("a\n\nb\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n a\n\n-b\n+B\n*** End Patch\n",
  );
  plan("plan/add", [dir("ws")], "*** Begin Patch\n*** Add File: new.txt\n+x\n+y\n*** End Patch\n");
  plan(
    "plan/add-nested",
    [dir("ws")],
    "*** Begin Patch\n*** Add File: deep/er/new.txt\n+x\n*** End Patch\n",
  );
  plan("plan/add-empty", [dir("ws")], "*** Begin Patch\n*** Add File: empty.txt\n*** End Patch\n");
  plan("plan/add-existing", [file("ws/a.txt", utf8("x"))], "*** Begin Patch\n*** Add File: a.txt\n+y\n*** End Patch\n");
  plan("plan/delete", [file("ws/a.txt", utf8("x\n"))], "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n");
  plan("plan/delete-missing", [dir("ws")], "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n");
  plan("plan/update-missing", [dir("ws")], updateA);
  plan("plan/directory-target", [dir("ws/sub")], "*** Begin Patch\n*** Update File: sub\n@@\n-one\n+ONE\n*** End Patch\n");
  plan(
    "plan/no-match",
    [file("ws/a.txt", utf8("alpha\nbeta\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-gamma\n+GAMMA\n*** End Patch\n",
  );
  plan(
    "plan/no-match-closest",
    [file("ws/a.txt", utf8("alpha\nbeta\ngamma\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n beta\n-delta\n+DELTA\n*** End Patch\n",
  );
  plan(
    "plan/empty-old-side",
    [file("ws/a.txt", utf8("a\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n+only\n*** End Patch\n",
  );
  plan(
    "plan/update-no-hunks",
    [file("ws/a.txt", utf8("a\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n*** End Patch\n",
  );
  plan(
    "plan/invalid-utf8-target",
    [file("ws/a.bin", Buffer.from([0x61, 0xff, 0x62, 0x0a, 0x63, 0x0a]))],
    "*** Begin Patch\n*** Update File: a.bin\n@@\n-c\n+C\n*** End Patch\n",
  );
  plan(
    "plan/multi-op",
    [file("ws/a.txt", utf8("one\ntwo\n")), file("ws/gone.txt", utf8("bye\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Add File: new.txt\n+hi\n*** Delete File: gone.txt\n*** End Patch\n",
  );
  plan(
    "plan/second-op-fails",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: missing.txt\n@@\n-x\n+y\n*** End Patch\n",
  );
  plan(
    "plan/outside-workspace",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: {out}/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  plan(
    "plan/outside-relative",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: ../out/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  plan(
    "plan/outside-allowed",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: {out}/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
    true,
  );
  plan(
    "plan/outside-relative-allowed",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: ../out/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
    true,
  );
  plan(
    "plan/patch-text-crlf",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\r\n*** Update File: a.txt\r\n@@\r\n-one\r\n+ONE\r\n*** End Patch\r\n",
  );
  plan(
    "plan/no-end-patch",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE",
  );
  // 没有 End Patch 且补丁以换行结尾：切出来的末尾空行会进 hunk 的上下文
  plan(
    "plan/no-end-patch-trailing-newline",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n",
  );
  plan(
    "plan/unicode-path",
    [file("ws/目录/文件.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: 目录/文件.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  plan(
    "plan/same-path-twice",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Delete File: a.txt\n*** Add File: a.txt\n+new\n*** End Patch\n",
  );

  // ---- applyPatch ---------------------------------------------------------
  apply("apply/update-lf", [file("ws/a.txt", utf8("one\ntwo\n"))], updateA);
  apply("apply/update-crlf", [file("ws/a.txt", utf8("one\r\ntwo\r\n"))], updateA);
  apply("apply/update-bom", [file("ws/a.txt", utf8("\uFEFFone\ntwo\n"))], updateA);
  apply("apply/update-no-trailing-newline", [file("ws/a.txt", utf8("one\ntwo"))], updateA);
  apply(
    "apply/update-empty-file",
    [file("ws/a.txt", utf8(""))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n\n+x\n*** End Patch\n",
  );
  apply(
    "apply/update-loose-trim",
    [file("ws/a.txt", utf8("    one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  apply(
    "apply/update-two-hunks",
    [file("ws/a.txt", utf8("a\nb\nc\nd\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-a\n+A\n@@\n-d\n+D\n*** End Patch\n",
  );
  apply("apply/add", [dir("ws")], "*** Begin Patch\n*** Add File: new.txt\n+x\n+y\n*** End Patch\n");
  apply(
    "apply/add-nested",
    [dir("ws")],
    "*** Begin Patch\n*** Add File: deep/er/new.txt\n+x\n*** End Patch\n",
  );
  apply("apply/add-empty", [dir("ws")], "*** Begin Patch\n*** Add File: empty.txt\n*** End Patch\n");
  apply(
    "apply/add-with-blank-line",
    [dir("ws")],
    "*** Begin Patch\n*** Add File: new.txt\n+x\n\n+z\n*** End Patch\n",
  );
  apply("apply/add-existing", [file("ws/a.txt", utf8("x"))], "*** Begin Patch\n*** Add File: a.txt\n+y\n*** End Patch\n");
  apply("apply/delete", [file("ws/a.txt", utf8("x\n"))], "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n");
  apply("apply/delete-missing", [dir("ws")], "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n");
  apply("apply/update-missing", [dir("ws")], updateA);
  apply("apply/directory-target", [dir("ws/sub")], "*** Begin Patch\n*** Update File: sub\n@@\n-one\n+ONE\n*** End Patch\n");
  apply(
    "apply/no-match",
    [file("ws/a.txt", utf8("alpha\nbeta\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-gamma\n+GAMMA\n*** End Patch\n",
  );
  apply(
    "apply/multi-op",
    [file("ws/a.txt", utf8("one\ntwo\n")), file("ws/gone.txt", utf8("bye\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Add File: new.txt\n+hi\n*** Delete File: gone.txt\n*** End Patch\n",
  );
  apply(
    "apply/second-op-fails-leaves-tree-untouched",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: missing.txt\n@@\n-x\n+y\n*** End Patch\n",
  );
  apply(
    "apply/no-hunks-leaves-tree-untouched",
    [file("ws/a.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n*** End Patch\n",
  );
  apply(
    "apply/invalid-utf8-target",
    [file("ws/a.bin", Buffer.from([0x61, 0xff, 0x62, 0x0a, 0x63, 0x0a]))],
    "*** Begin Patch\n*** Update File: a.bin\n@@\n-c\n+C\n*** End Patch\n",
  );
  apply(
    "apply/outside-workspace",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: {out}/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  apply(
    "apply/outside-allowed",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: {out}/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
    true,
  );
  apply(
    "apply/outside-relative-allowed",
    [dir("ws"), file("out/b.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: ../out/b.txt\n@@\n-one\n+ONE\n*** End Patch\n",
    true,
  );
  apply(
    "apply/patch-text-crlf",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\r\n*** Update File: a.txt\r\n@@\r\n-one\r\n+ONE\r\n*** End Patch\r\n",
  );
  apply(
    "apply/no-end-patch",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE",
  );
  apply(
    "apply/unicode-path",
    [file("ws/目录/文件.txt", utf8("one\n"))],
    "*** Begin Patch\n*** Update File: 目录/文件.txt\n@@\n-one\n+ONE\n*** End Patch\n",
  );
  apply(
    "apply/same-path-twice",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Delete File: a.txt\n*** Add File: a.txt\n+new\n*** End Patch\n",
  );
  apply(
    "apply/unprefixed-context",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@\none\n+ONE\n*** End Patch\n",
  );
  apply(
    "apply/hunk-header-with-coords",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    "*** Begin Patch\n*** Update File: a.txt\n@@ -1,2 +1,2 @@\n-one\n+ONE\n*** End Patch\n",
  );
  apply(
    "apply/no-leftover-temp-files",
    [file("ws/a.txt", utf8("one\ntwo\n"))],
    updateA,
  );

  return cases;
}

/** 把 fixtures 里的 spec 物化成真实文件树。 */
async function materialize(root, tree) {
  for (const entry of tree) {
    const target = path.join(root, ...entry.path.split("/"));
    if (entry.type === "dir") {
      await mkdir(target, { recursive: true });
      continue;
    }
    await mkdir(path.dirname(target), { recursive: true });
    const bytes = entry.bytes;
    if (bytes.kind === "b64") {
      await writeFile(target, Buffer.from(bytes.data, "base64"));
    } else if (bytes.kind === "fill") {
      await writeFile(target, Buffer.alloc(bytes.count, bytes.byte));
    } else if (bytes.kind === "fillTail") {
      await writeFile(
        target,
        Buffer.concat([Buffer.alloc(bytes.count, bytes.byte), Buffer.from(bytes.tail, "base64")]),
      );
    } else {
      throw new Error(`unknown bytes kind: ${bytes.kind}`);
    }
  }
}

const INLINE_FILE_LIMIT = 65536;

/** 走整棵树，录下「请求之后」的文件树与文件字节。 */
async function snapshot(root) {
  const entries = [];
  async function walk(directory, prefix) {
    const names = (await readdir(directory)).sort();
    for (const name of names) {
      const full = path.join(directory, name);
      const relative = prefix ? `${prefix}/${name}` : name;
      const info = await stat(full);
      if (info.isDirectory()) {
        entries.push({ path: relative, type: "dir" });
        await walk(full, relative);
        continue;
      }
      const bytes = await readFile(full);
      const record = { path: relative, type: "file", size: bytes.length, sha256: sha256(bytes) };
      if (bytes.length <= INLINE_FILE_LIMIT) record.b64 = b64(bytes);
      entries.push(record);
    }
  }
  await walk(root, "");
  entries.sort((left, right) => (left.path < right.path ? -1 : left.path > right.path ? 1 : 0));
  return entries;
}

/** 把结果里的绝对路径换成 `{ws}` / `{out}`，否则两边临时目录不同就永远对不上。 */
function tokenize(value, roots) {
  if (typeof value === "string") {
    let out = value;
    for (const [token, root] of roots) out = out.split(root).join(token);
    return out;
  }
  if (Array.isArray(value)) return value.map((item) => tokenize(item, roots));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = tokenize(item, roots);
    return out;
  }
  return value;
}

function substitute(text, roots) {
  let out = text;
  for (const [token, root] of roots) out = out.split(token).join(root);
  return out;
}

async function runFileCase(spec) {
  const root = await mkdtemp(path.join(os.tmpdir(), "meow-patch-contract-"));
  try {
    await materialize(root, spec.tree);
    // 临时目录本身可能是 junction / 8.3 短路径：workspace 与越界目标都先 realpath，
    // 否则 Node 的 resolveToolPath 会把展开后的路径写进结果，Rust 侧对不上
    const resolveRoot = async (name) => {
      const target = path.join(root, name);
      return stat(target).then(
        () => realpath(target),
        () => target,
      );
    };
    const roots = [
      ["{out}", await resolveRoot("out")],
      ["{ws}", await resolveRoot("ws")],
    ];
    const resolvedWs = roots[1][1];

    let captured;
    if (spec.op === "readTextFile") {
      const target = path.join(root, ...spec.args.path.split("/"));
      captured = await captureAsync(() =>
        readTextFile(target, spec.args.headOnly ? { headOnly: true } : {}),
      );
    } else {
      const patchText = substitute(spec.args.patchText, roots);
      const run = spec.op === "planPatch" ? planPatch : applyPatch;
      captured = await captureAsync(() =>
        run(resolvedWs, patchText, { allowOutsideWorkspace: Boolean(spec.args.allowOutsideWorkspace) }),
      );
    }

    const after = await snapshot(root);
    return {
      name: spec.name,
      op: spec.op,
      tree: spec.tree,
      args: spec.args,
      result: captured.result === undefined ? null : tokenize(captured.result, roots),
      error: captured.error === undefined ? null : tokenize(captured.error, roots),
      after,
    };
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

const command = process.argv[2] ?? "record";
const pureCases = buildPureCases();
const purePayload = {
  patchTexts: PATCH_TEXTS,
  contents: CONTENTS,
  needles: NEEDLES,
  newStrings: NEW_STRINGS,
  buffers: BUFFERS.map((buffer) => b64(buffer)),
  textFiles: TEXT_FILES,
  multiEditInputs: MULTI_EDIT_INPUTS,
  cases: pureCases,
};

const fileSpecs = buildFileCases();
const fileCases = [];
for (const spec of fileSpecs) {
  fileCases.push(await runFileCase(spec));
}
const filePayload = { cases: fileCases };

if (command === "record") {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    path.join(fixturesDir, "pure.json"),
    `${JSON.stringify(purePayload, null, 2)}\n`,
    "utf8",
  );
  await writeFile(
    path.join(fixturesDir, "files.json"),
    `${JSON.stringify(filePayload, null, 2)}\n`,
    "utf8",
  );
  console.log(
    `recorded ${pureCases.length} pure cases + ${fileCases.length} file cases to meowcode-rs/fixtures/patch/`,
  );
} else if (command === "check") {
  const storedPure = JSON.parse(await readFile(path.join(fixturesDir, "pure.json"), "utf8"));
  const storedFiles = JSON.parse(await readFile(path.join(fixturesDir, "files.json"), "utf8"));
  const samePure = JSON.stringify(storedPure.cases) === JSON.stringify(purePayload.cases);
  const sameFiles = JSON.stringify(storedFiles.cases) === JSON.stringify(filePayload.cases);
  console.log(
    samePure ? `${pureCases.length} pure cases match` : "pure.json is stale",
  );
  console.log(
    sameFiles ? `${fileCases.length} file cases match` : "files.json is stale",
  );
  if (!samePure || !sameFiles) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
