#!/usr/bin/env node
/**
 * 写类文件工具的契约 fixtures（`meowcode-rs/fixtures/tool-write/`）。
 *
 *   node scripts/rust-tool-write-contract.mjs write    生成用例表 `cases.json`
 *   node scripts/rust-tool-write-contract.mjs record   用 Node 的 `executeTool` 逐个跑用例，把
 *                                                       `ToolResult` 与**请求之后的文件树**
 *                                                       （每个文件的原始字节）录到 `node/<name>.json`
 *
 * 为什么单独一份：写路径的契约一半在 `ToolResult`、一半在盘上——`shapeForWrite` 的行尾/BOM
 * 整形、`multi_edit` 的原子性、`apply_patch` 的「预校验全过才落盘」，都只体现在文件树里。
 * 只比输出文本会漏掉一大半。
 *
 * 每条用例一个全新的工作区（`<tmp>/meow-tool-write-XXXX/ws`）：写用例会改盘，复用会让顺序
 * 影响结果；工作区放在一层临时目录里，`../` 越界写出来的文件也落在可清理的范围内。
 *
 * 归一化（Node 与 Rust 两侧同一份规格）：
 *  - 临时目录的绝对路径 → `<root>`（出现在 io 错误文案里）；
 *  - 全同字节且 ≥ 64 KiB 的文件 → `{"$fill":{"byte":B,"size":N}}`，否则 4 MB 的 fixture
 *    会把仓库撑爆（展开后逐字节比对，精度不变）；
 *  - 输入里的 `{"$repeat":{"unit":…,"times":…}}` 展开成重复字符串，用来造超长内容。
 */
import { promises as fs } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, readlink, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tool-write");
const casesPath = path.join(fixturesDir, "cases.json");
const recordingsDir = path.join(fixturesDir, "node");

const ROOT_PLACEHOLDER = "<root>";
/** 全同字节的大文件用 `$fill` 表示的阈值。 */
const FILL_THRESHOLD = 65_536;

const { executeTool } = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "tools.js")).href
);
const { recordRead } = await import(
  pathToFileURL(path.join(repoRoot, "dist", "agent", "read-state.js")).href
);

// ---------------------------------------------------------------------------
// 用例表构造
// ---------------------------------------------------------------------------

const b64 = (text) => Buffer.from(text, "utf8").toString("base64");
const bytes = (list) => Buffer.from(list).toString("base64");

const cases = [];
/**
 * @param {string} name
 * @param {string} tool
 * @param {unknown} input
 * @param {{ tree?: {dirs?: string[], files?: Record<string, unknown>}, setup?: unknown[], allowOutsideWorkspace?: boolean }} [extra]
 */
function add(name, tool, input, extra = {}) {
  cases.push({
    name,
    tool,
    input,
    allowOutsideWorkspace: extra.allowOutsideWorkspace === true,
    tree: { dirs: extra.tree?.dirs ?? [], files: extra.tree?.files ?? {} },
    setup: extra.setup ?? [],
  });
}

const tree = (files = {}, dirs = []) => ({ files, dirs });
const file = (text) => b64(text);
const fill = (size, byte = 97) => ({ $fill: { byte, size } });
const repeat = (unit, times) => ({ $repeat: { unit, times } });
const chmod = (p, mode) => ({ op: "chmod", path: p, mode });
const recordReadOp = (p) => ({ op: "recordRead", path: p });
const writeOp = (p, text) => ({ op: "write", path: p, base64: file(text) });

// ---- 共享素材 -------------------------------------------------------------

const LF_SRC = "alpha\nbeta\ngamma\ndelta\n";
const CRLF_SRC = "alpha\r\nbeta\r\ngamma\r\ndelta\r\n";
const BOM_LF_SRC = "\uFEFFalpha\nbeta\ngamma\n";
const BOM_CRLF_SRC = "\uFEFFalpha\r\nbeta\r\ngamma\r\n";
const CODE_SRC = [
  "function a() {",
  "  return 1;",
  "}",
  "",
  "function b() {",
  "  return 2;",
  "}",
  "",
].join("\n");
const CODE_CRLF = CODE_SRC.replace(/\n/g, "\r\n");
const BIG_LINES = Array.from({ length: 50 }, (_, index) => `line ${index}`).join("\n");
const BIG_LINES_CRLF = BIG_LINES.replace(/\n/g, "\r\n");
const HUNDRED_LINES = Array.from({ length: 100 }, (_, index) => `row ${index}`).join("\n");
const LONG_LINE = `${"x".repeat(400)} needle ${"y".repeat(400)}`;

const BINARY = bytes([0x41, 0x00, 0x42, 0x43]);
const NOT_UTF8 = bytes([0xc3, 0x28, 0x61]);
const OVER_MAX = 4 * 1024 * 1024 + 1;
const EXACT_MAX = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

add("write-new-basic", "write_file", { path: "a.txt", content: "hello\n" });
add("write-new-no-trailing-newline", "write_file", { path: "a.txt", content: "hello" });
add("write-new-empty", "write_file", { path: "a.txt", content: "" });
add("write-new-nested-dirs", "write_file", { path: "deep/er/a.txt", content: "x\n" });
add("write-new-in-existing-dir", "write_file", { path: "sub/a.txt", content: "x\n" }, {
  tree: tree({}, ["sub"]),
});
add("write-new-crlf-content", "write_file", { path: "a.txt", content: "a\r\nb\r\n" });
add("write-new-lone-cr", "write_file", { path: "a.txt", content: "a\rb\n" });
add("write-new-only-cr", "write_file", { path: "a.txt", content: "\r" });
add("write-new-bom-in-content", "write_file", { path: "a.txt", content: "\uFEFFhi\n" });
add("write-new-cjk", "write_file", { path: "a.txt", content: "中文内容\n第二行\n" });
add("write-new-emoji", "write_file", { path: "a.txt", content: "a😀b\n" });
add("write-new-nul-byte", "write_file", { path: "a.txt", content: "a\u0000b\n" });
add("write-new-mixed-eol", "write_file", { path: "a.txt", content: "a\nb\r\nc\rd" });

add("write-overwrite-lf-with-lf", "write_file", { path: "a.txt", content: "one\ntwo\n" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("write-overwrite-lf-with-crlf", "write_file", { path: "a.txt", content: "one\r\ntwo\r\n" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("write-overwrite-crlf-with-lf", "write_file", { path: "a.txt", content: "one\ntwo\n" }, {
  tree: tree({ "a.txt": file(CRLF_SRC) }),
});
add("write-overwrite-crlf-with-crlf", "write_file", { path: "a.txt", content: "one\r\ntwo\r\n" }, {
  tree: tree({ "a.txt": file(CRLF_SRC) }),
});
add("write-overwrite-crlf-with-mixed", "write_file", { path: "a.txt", content: "a\nb\r\nc\r" }, {
  tree: tree({ "a.txt": file(CRLF_SRC) }),
});
add("write-overwrite-bom-preserved", "write_file", { path: "a.txt", content: "x\ny\n" }, {
  tree: tree({ "a.txt": file(BOM_LF_SRC) }),
});
add("write-overwrite-bom-crlf", "write_file", { path: "a.txt", content: "x\ny\n" }, {
  tree: tree({ "a.txt": file(BOM_CRLF_SRC) }),
});
add("write-overwrite-no-bom-with-bom-content", "write_file", { path: "a.txt", content: "\uFEFFx\n" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("write-overwrite-bom-with-bom-content", "write_file", { path: "a.txt", content: "\uFEFFx\n" }, {
  tree: tree({ "a.txt": file(BOM_LF_SRC) }),
});
add("write-overwrite-empty-content", "write_file", { path: "a.txt", content: "" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("write-overwrite-same-content", "write_file", { path: "a.txt", content: LF_SRC }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("write-overwrite-empty-file", "write_file", { path: "a.txt", content: "x" }, {
  tree: tree({ "a.txt": file("") }),
});
add("write-overwrite-crlf-only-file", "write_file", { path: "a.txt", content: "x\n" }, {
  tree: tree({ "a.txt": file("\r\n") }),
});
add("write-overwrite-bom-only-file", "write_file", { path: "a.txt", content: "x" }, {
  tree: tree({ "a.txt": file("\uFEFF") }),
});

add("write-directory-target", "write_file", { path: "d", content: "x" }, { tree: tree({}, ["d"]) });
add("write-binary-target", "write_file", { path: "a.bin", content: "x" }, {
  tree: tree({ "a.bin": BINARY }),
});
add("write-not-utf8-target", "write_file", { path: "a.txt", content: "x" }, {
  tree: tree({ "a.txt": NOT_UTF8 }),
});
add("write-too-large-target", "write_file", { path: "big.txt", content: "x" }, {
  tree: tree({ "big.txt": fill(OVER_MAX) }),
});
add("write-exactly-max-target", "write_file", { path: "big.txt", content: "x" }, {
  tree: tree({ "big.txt": fill(EXACT_MAX) }),
});

add("write-outside-relative", "write_file", { path: "../x.txt", content: "x" });
add("write-outside-absolute", "write_file", { path: "<root>/../x.txt", content: "x" });
add("write-outside-allowed-relative", "write_file", { path: "../outside.txt", content: "x\n" }, {
  allowOutsideWorkspace: true,
});
add("write-outside-allowed-absolute", "write_file", { path: "<root>/../outside2.txt", content: "x\n" }, {
  allowOutsideWorkspace: true,
});
add("write-absolute-inside", "write_file", { path: "<root>/sub/a.txt", content: "x\n" }, {
  tree: tree({}, ["sub"]),
});
add("write-inside-via-dotdot", "write_file", { path: "sub/../a.txt", content: "x\n" }, {
  tree: tree({}, ["sub"]),
});
add("write-inside-via-dot", "write_file", { path: "./a.txt", content: "x\n" });
add("write-empty-path", "write_file", { path: "", content: "x" });
add("write-missing-path-arg", "write_file", { content: "x" });
add("write-numeric-path", "write_file", { path: 5, content: "x" });
add("write-null-content", "write_file", { path: "a.txt", content: null });
add("write-numeric-content", "write_file", { path: "a.txt", content: 42 });
add("write-bool-content", "write_file", { path: "a.txt", content: true });
add("write-array-content", "write_file", { path: "a.txt", content: ["a", "b"] });
add("write-object-content", "write_file", { path: "a.txt", content: { a: 1 } });
add("write-path-with-spaces", "write_file", { path: "my file.txt", content: "x\n" });
add("write-path-unicode", "write_file", { path: "文件.txt", content: "x\n" });
add("write-path-dots", "write_file", { path: "sub/./a.txt", content: "x\n" }, {
  tree: tree({}, ["sub"]),
});

add("write-readonly-target", "write_file", { path: "ro.txt", content: "new\n" }, {
  tree: tree({ "ro.txt": file("old\n") }),
  setup: [chmod("ro.txt", 0o444)],
});
add("write-parent-is-file", "write_file", { path: "f.txt/sub.txt", content: "x" }, {
  tree: tree({ "f.txt": file("x") }),
});
add("write-under-file-deep", "write_file", { path: "f.txt/a/b.txt", content: "x" }, {
  tree: tree({ "f.txt": file("x") }),
});

add("write-guard-refuses", "write_file", { path: "big.txt", content: BIG_LINES.replace("line 10", "line ten") }, {
  tree: tree({ "big.txt": file(BIG_LINES) }),
});
add("write-guard-allows-with-force", "write_file", {
  path: "big.txt",
  content: BIG_LINES.replace("line 10", "line ten"),
  force: true,
}, { tree: tree({ "big.txt": file(BIG_LINES) }) });
add("write-guard-allows-big-change", "write_file", {
  path: "big.txt",
  content: Array.from({ length: 50 }, (_, index) => `other ${index}`).join("\n"),
}, { tree: tree({ "big.txt": file(BIG_LINES) }) });
add("write-guard-ignores-small-file", "write_file", {
  path: "small.txt",
  content: Array.from({ length: 39 }, (_, index) => `line ${index}`).join("\n").replace("line 3", "line three"),
}, {
  tree: tree({
    "small.txt": file(Array.from({ length: 39 }, (_, index) => `line ${index}`).join("\n")),
  }),
});
add("write-guard-boundary-40", "write_file", {
  path: "b40.txt",
  content: Array.from({ length: 40 }, (_, index) => `line ${index}`).join("\n").replace("line 3", "line three"),
}, {
  tree: tree({
    "b40.txt": file(Array.from({ length: 40 }, (_, index) => `line ${index}`).join("\n")),
  }),
});
add("write-guard-crlf-before", "write_file", {
  path: "big.txt",
  content: BIG_LINES.replace("line 10", "line ten"),
}, { tree: tree({ "big.txt": file(BIG_LINES_CRLF) }) });
add("write-guard-duplicate-lines", "write_file", {
  path: "dup.txt",
  content: Array.from({ length: 50 }, () => "same").join("\n").replace("same", "other"),
}, {
  tree: tree({ "dup.txt": file(Array.from({ length: 50 }, () => "same").join("\n")) }),
});
add("write-guard-trailing-blank", "write_file", {
  path: "big.txt",
  content: `${BIG_LINES.replace("line 10", "line ten")}\n`,
}, { tree: tree({ "big.txt": file(`${BIG_LINES}\n`) }) });
add("write-guard-force-truthy-string", "write_file", {
  path: "big.txt",
  content: BIG_LINES.replace("line 10", "line ten"),
  force: "yes",
}, { tree: tree({ "big.txt": file(BIG_LINES) }) });
add("write-guard-force-zero", "write_file", {
  path: "big.txt",
  content: BIG_LINES.replace("line 10", "line ten"),
  force: 0,
}, { tree: tree({ "big.txt": file(BIG_LINES) }) });

add("write-huge-new-content", "write_file", { path: "huge.txt", content: repeat("a", 5_000_000) });
add("write-huge-overwrite", "write_file", { path: "a.txt", content: repeat("a", 5_000_000) }, {
  tree: tree({ "a.txt": file("small\n") }),
});
add("write-huge-crlf-target", "write_file", { path: "a.txt", content: repeat("a", 5_000_000) }, {
  tree: tree({ "a.txt": file(CRLF_SRC) }),
});
add("write-huge-content-guard", "write_file", { path: "big.txt", content: repeat("a", 5_000_000) }, {
  tree: tree({ "big.txt": file(BIG_LINES) }),
});

// ---------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------

add("edit-unique-exact", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 11;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-unique-multiline-exact", "edit_file", {
  path: "a.ts",
  oldString: "function a() {\n  return 1;\n}",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });
add("edit-not-found-simple", "edit_file", { path: "a.ts", oldString: "zzz", newString: "x" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-not-found-with-line-numbers", "edit_file", { path: "a.txt", oldString: "1: alpha", newString: "x" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("edit-not-found-closest-lines", "edit_file", { path: "a.txt", oldString: "Beta", newString: "x" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("edit-not-found-large-file", "edit_file", { path: "a.txt", oldString: "zzz", newString: "x" }, {
  tree: tree({ "a.txt": file(HUNDRED_LINES) }),
});
add("edit-not-found-empty-old", "edit_file", { path: "a.txt", oldString: "", newString: "x" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("edit-not-found-whitespace-old", "edit_file", { path: "a.txt", oldString: "   \n  ", newString: "x" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("edit-not-found-80-lines", "edit_file", { path: "a.txt", oldString: "zzz", newString: "x" }, {
  tree: tree({
    "a.txt": file(Array.from({ length: 80 }, (_, index) => `row ${index}`).join("\n")),
  }),
});
add("edit-not-found-81-lines", "edit_file", { path: "a.txt", oldString: "zzz", newString: "x" }, {
  tree: tree({
    "a.txt": file(Array.from({ length: 81 }, (_, index) => `row ${index}`).join("\n")),
  }),
});
add("edit-long-line-match", "edit_file", { path: "a.txt", oldString: "needle", newString: "x" }, {
  tree: tree({ "a.txt": file(`${LONG_LINE}\nother\n`) }),
});
add("edit-not-found-closest-slice-200", "edit_file", { path: "a.txt", oldString: "NEEDLE", newString: "x" }, {
  tree: tree({ "a.txt": file(`${LONG_LINE}\nother\n`) }),
});
add("edit-not-found-needle-slice-60", "edit_file", {
  path: "a.txt",
  oldString: `nope-${"q".repeat(120)}`,
  newString: "x",
}, { tree: tree({ "a.txt": file(HUNDRED_LINES) }) });
add("edit-not-found-body-slice-4000", "edit_file", { path: "a.txt", oldString: "zzz", newString: "x" }, {
  tree: tree({
    "a.txt": file(Array.from({ length: 70 }, (_, index) => `row ${index} ${"p".repeat(80)}`).join("\n")),
  }),
});

add("edit-not-unique-two", "edit_file", { path: "a.ts", oldString: "return", newString: "yield" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-not-unique-many", "edit_file", { path: "a.txt", oldString: "x", newString: "y" }, {
  tree: tree({ "a.txt": file("x\n".repeat(12)) }),
});
add("edit-not-unique-multiline", "edit_file", {
  path: "a.txt",
  oldString: "a\nb",
  newString: "c",
}, { tree: tree({ "a.txt": file("a\nb\na\nb\n") }) });
add("edit-not-unique-emoji-offsets", "edit_file", { path: "a.txt", oldString: "x", newString: "y" }, {
  tree: tree({ "a.txt": file("😀x\n😀😀x\n") }),
});
add("edit-not-unique-cjk", "edit_file", { path: "a.txt", oldString: "中文", newString: "汉字" }, {
  tree: tree({ "a.txt": file("中文\n第二行\n中文\n") }),
});

add("edit-replace-all-two", "edit_file", { path: "a.ts", oldString: "return", newString: "yield", replaceAll: true }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-replace-all-many", "edit_file", { path: "a.txt", oldString: "x", newString: "y", replaceAll: true }, {
  tree: tree({ "a.txt": file("x\n".repeat(12)) }),
});
add("edit-replace-all-single", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 11;", replaceAll: true }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-replace-all-not-found", "edit_file", { path: "a.ts", oldString: "zzz", newString: "y", replaceAll: true }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-replace-all-overlapping", "edit_file", {
  path: "a.txt",
  oldString: "a\na",
  newString: "b",
  replaceAll: true,
}, { tree: tree({ "a.txt": file("a\na\na\na\n") }) });
add("edit-replace-all-expanding", "edit_file", {
  path: "a.txt",
  oldString: "x",
  newString: "xx",
  replaceAll: true,
}, { tree: tree({ "a.txt": file("x-x-x\n") }) });

add("edit-level-line-ending", "edit_file", {
  path: "a.ts",
  oldString: "function a() {\n  return 1;\n}",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_CRLF) }) });
add("edit-level-line-ending-single-line", "edit_file", {
  path: "a.ts",
  oldString: "return 1;",
  newString: "return 11;",
}, { tree: tree({ "a.ts": file(CODE_CRLF) }) });
add("edit-level-line-number-prefix", "edit_file", {
  path: "a.ts",
  oldString: "2:   return 1;",
  newString: "  return 11;",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });
add("edit-level-line-number-prefix-multiline", "edit_file", {
  path: "a.ts",
  oldString: "1: function a() {\n2:   return 1;\n3: }",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });
add("edit-level-rstrip", "edit_file", { path: "a.ts", oldString: "return 1;   ", newString: "return 11;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-level-rstrip-tabs", "edit_file", { path: "a.ts", oldString: "return 1;\t\t", newString: "return 11;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-level-rstrip-multiline", "edit_file", {
  path: "a.ts",
  oldString: "function a() {  \n  return 1;  \n}",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });
add("edit-level-trim", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 11;" }, {
  tree: tree({ "a.ts": file("function a() {\n        return 1;\n}\n") }),
});
add("edit-level-trim-multiline", "edit_file", {
  path: "a.ts",
  oldString: "function a() {\nreturn 1;\n}",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });
add("edit-level-unicode-quotes", "edit_file", { path: "a.txt", oldString: "say \"hi\"", newString: "say \"bye\"" }, {
  tree: tree({ "a.txt": file("say \u201Chi\u201D\n") }),
});
add("edit-level-unicode-single-quotes", "edit_file", { path: "a.txt", oldString: "it's", newString: "it is" }, {
  tree: tree({ "a.txt": file("it\u2019s\n") }),
});
add("edit-level-unicode-dash", "edit_file", { path: "a.txt", oldString: "a-b", newString: "a+b" }, {
  tree: tree({ "a.txt": file("a\u2014b\n") }),
});
add("edit-level-unicode-nbsp", "edit_file", { path: "a.txt", oldString: "a b", newString: "a_b" }, {
  tree: tree({ "a.txt": file("a\u00A0b\n") }),
});
// 省略号只在「整行比较」时被归一；单行搜索走的是字符类展开，`...` 匹配不上 `…`
add("edit-unicode-ellipsis-not-matched", "edit_file", { path: "a.txt", oldString: "wait...", newString: "wait!" }, {
  tree: tree({ "a.txt": file("wait\u2026\n") }),
});
add("edit-level-unicode-multiline", "edit_file", {
  path: "a.txt",
  oldString: "say \"hi\"\nsay \"bye\"",
  newString: "say \"yo\"\nsay \"yo\"",
}, { tree: tree({ "a.txt": file("say \u201Chi\u201D\nsay \u201Cbye\u201D\n") }) });
add("edit-exact-match-not-unique", "edit_file", { path: "a.txt", oldString: "a", newString: "b" }, {
  tree: tree({ "a.txt": file("  a\na\n") }),
});

add("edit-newstring-line-ending", "edit_file", {
  path: "a.ts",
  oldString: "return 1;",
  newString: "return\n11;",
}, { tree: tree({ "a.ts": file(CODE_CRLF) }) });
add("edit-newstring-empty", "edit_file", { path: "a.ts", oldString: "  return 1;\n", newString: "" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-newstring-same-as-old", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 1;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-count-multiple", "edit_file", { path: "a.txt", oldString: "x", newString: "y", replaceAll: true }, {
  tree: tree({ "a.txt": file("x\nx\nx\n") }),
});
add("edit-snippet-hidden-lines", "edit_file", {
  path: "a.txt",
  oldString: Array.from({ length: 40 }, (_, index) => `row ${index}`).join("\n"),
  newString: Array.from({ length: 40 }, (_, index) => `ROW ${index}`).join("\n"),
}, { tree: tree({ "a.txt": file(`${HUNDRED_LINES}\n`) }) });
add("edit-snippet-present", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 11;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
});
add("edit-multiline-trailing-newline", "edit_file", {
  path: "a.ts",
  oldString: "function a() {\n  return 1;\n}\n",
  newString: "function a() {\n  return 11;\n}\n",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });
add("edit-multiline-no-trailing-newline", "edit_file", {
  path: "a.ts",
  oldString: "function a() {\n  return 1;\n}",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_SRC) }) });

add("edit-stale", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 11;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
  setup: [recordReadOp("a.ts"), writeOp("a.ts", `${CODE_SRC}// touched\n`)],
});
add("edit-stale-replace-all", "edit_file", {
  path: "a.ts",
  oldString: "return",
  newString: "yield",
  replaceAll: true,
}, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
  setup: [recordReadOp("a.ts"), writeOp("a.ts", `${CODE_SRC}// touched\n`)],
});
add("edit-stale-not-unique", "edit_file", { path: "a.ts", oldString: "return", newString: "yield" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
  setup: [recordReadOp("a.ts"), writeOp("a.ts", `${CODE_SRC}// touched\n`)],
});
add("edit-not-stale-after-read", "edit_file", { path: "a.ts", oldString: "return 1;", newString: "return 11;" }, {
  tree: tree({ "a.ts": file(CODE_SRC) }),
  setup: [recordReadOp("a.ts")],
});

add("edit-binary", "edit_file", { path: "a.bin", oldString: "x", newString: "y" }, {
  tree: tree({ "a.bin": BINARY }),
});
add("edit-not-utf8", "edit_file", { path: "a.txt", oldString: "x", newString: "y" }, {
  tree: tree({ "a.txt": NOT_UTF8 }),
});
add("edit-too-large", "edit_file", { path: "big.txt", oldString: "x", newString: "y" }, {
  tree: tree({ "big.txt": fill(OVER_MAX) }),
});
add("edit-directory", "edit_file", { path: "d", oldString: "x", newString: "y" }, {
  tree: tree({}, ["d"]),
});
add("edit-missing-file", "edit_file", { path: "nope.txt", oldString: "x", newString: "y" });
add("edit-outside", "edit_file", { path: "../x.txt", oldString: "x", newString: "y" });
add("edit-outside-allowed", "edit_file", {
  path: "<root>/../outside.txt",
  oldString: "x",
  newString: "y\n",
}, {
  tree: tree({ "a.txt": file("x\n") }),
  allowOutsideWorkspace: true,
  setup: [writeOp("../outside.txt", "x\n")],
});
add("edit-readonly-target", "edit_file", { path: "ro.txt", oldString: "old", newString: "new" }, {
  tree: tree({ "ro.txt": file("old\n") }),
  setup: [chmod("ro.txt", 0o444)],
});
add("edit-empty-path", "edit_file", { path: "", oldString: "x", newString: "y" });
add("edit-missing-path-arg", "edit_file", { oldString: "x", newString: "y" });
add("edit-numeric-old", "edit_file", { path: "a.txt", oldString: 5, newString: "y" }, {
  tree: tree({ "a.txt": file("5\n") }),
});
add("edit-null-new", "edit_file", { path: "a.txt", oldString: "alpha", newString: null }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("edit-replace-all-truthy-string", "edit_file", {
  path: "a.txt",
  oldString: "x",
  newString: "y",
  replaceAll: "false",
}, { tree: tree({ "a.txt": file("x\nx\n") }) });
add("edit-replace-all-zero", "edit_file", {
  path: "a.txt",
  oldString: "x",
  newString: "y",
  replaceAll: 0,
}, { tree: tree({ "a.txt": file("x\nx\n") }) });
add("edit-bom-preserved", "edit_file", { path: "a.txt", oldString: "alpha", newString: "ALPHA" }, {
  tree: tree({ "a.txt": file(BOM_LF_SRC) }),
});
add("edit-bom-crlf", "edit_file", { path: "a.txt", oldString: "alpha", newString: "ALPHA" }, {
  tree: tree({ "a.txt": file(BOM_CRLF_SRC) }),
});
add("edit-crlf-multiline-newline", "edit_file", {
  path: "a.ts",
  oldString: "function a() {\n  return 1;\n}",
  newString: "function a() {\n  return 11;\n}",
}, { tree: tree({ "a.ts": file(CODE_CRLF) }) });

// ---------------------------------------------------------------------------
// multi_edit
// ---------------------------------------------------------------------------

const twoFiles = tree({ "a.txt": file(LF_SRC), "b.txt": file("one\ntwo\nthree\n") });

add("multi-single-file-single-edit", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-single-file-two-edits", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "alpha", newString: "ALPHA" },
    { oldString: "beta", newString: "BETA" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-single-file-three-edits", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "alpha", newString: "ALPHA" },
    { oldString: "beta", newString: "BETA" },
    { oldString: "gamma", newString: "GAMMA" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-two-files", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "one", newString: "ONE" },
  ],
}, { tree: twoFiles });
add("multi-three-files", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "one", newString: "ONE" },
    { path: "c.txt", oldString: "x", newString: "X" },
  ],
}, { tree: tree({ ...twoFiles.files, "c.txt": file("x\ny\n") }) });
add("multi-group-order", "multi_edit", {
  edits: [
    { path: "b.txt", oldString: "one", newString: "ONE" },
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
  ],
}, { tree: twoFiles });
add("multi-duplicate-path-grouping", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "a.txt", oldString: "beta", newString: "BETA" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-duplicate-path-different-spelling", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "./a.txt", oldString: "beta", newString: "BETA" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-nested-path", "multi_edit", {
  path: "sub/a.txt",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, { tree: tree({ "sub/a.txt": file(LF_SRC) }) });

add("multi-abort-not-found", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "zzz", newString: "x" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-abort-not-found-group2", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "zzz", newString: "x" },
  ],
}, { tree: twoFiles });
add("multi-abort-not-unique", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "a", newString: "x" }],
}, { tree: tree({ "a.txt": file("a\na\n") }) });
add("multi-abort-not-unique-group2", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "o", newString: "0" },
  ],
}, { tree: twoFiles });
add("multi-abort-at-edit-2-of-3", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "alpha", newString: "ALPHA" },
    { oldString: "zzz", newString: "x" },
    { oldString: "beta", newString: "BETA" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-abort-at-edit-1-of-1", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "zzz", newString: "x" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-abort-missing-file", "multi_edit", {
  path: "nope.txt",
  edits: [{ oldString: "x", newString: "y" }],
});
add("multi-abort-directory", "multi_edit", {
  path: "d",
  edits: [{ oldString: "x", newString: "y" }],
}, { tree: tree({}, ["d"]) });
add("multi-abort-binary", "multi_edit", {
  path: "a.bin",
  edits: [{ oldString: "x", newString: "y" }],
}, { tree: tree({ "a.bin": BINARY }) });
add("multi-abort-outside", "multi_edit", {
  path: "../x.txt",
  edits: [{ oldString: "x", newString: "y" }],
});
add("multi-abort-outside-group2", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "../x.txt", oldString: "x", newString: "y" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });

add("multi-no-changes", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha", newString: "alpha" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-no-changes-mixed", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "alpha" },
    { path: "b.txt", oldString: "one", newString: "ONE" },
  ],
}, { tree: twoFiles });

add("multi-empty-edits", "multi_edit", { path: "a.txt", edits: [] });
add("multi-edits-not-array", "multi_edit", { path: "a.txt", edits: "x" });
add("multi-missing-path", "multi_edit", { edits: [{ oldString: "x", newString: "y" }] });
add("multi-missing-oldstring", "multi_edit", { path: "a.txt", edits: [{ newString: "y" }] }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("multi-top-level-path-fallback", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-per-edit-path-overrides", "multi_edit", {
  path: "a.txt",
  edits: [{ path: "b.txt", oldString: "one", newString: "ONE" }],
}, { tree: twoFiles });
add("multi-path-trimming", "multi_edit", {
  path: "  a.txt  ",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("multi-replace-all", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "a", newString: "A", replaceAll: true }],
}, { tree: tree({ "a.txt": file("a\na\na\n") }) });
add("multi-replace-all-mixed", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "a", newString: "A", replaceAll: true },
    { oldString: "b", newString: "B" },
  ],
}, { tree: tree({ "a.txt": file("a\nb\na\n") }) });
add("multi-level-aggregation", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "alpha", newString: "ALPHA" },
    { oldString: "  beta  ", newString: "BETA" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
// 两条都是精确命中 → 回执不带级别提示
add("multi-level-all-exact", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "  beta  ", newString: "BETA" },
    { oldString: "gam\u2014ma", newString: "GAMMA" },
  ],
}, { tree: tree({ "a.txt": file("alpha\n  beta  \ngam\u2014ma\n") }) });
add("multi-count-aggregation", "multi_edit", {
  path: "a.txt",
  edits: [
    { oldString: "a", newString: "A", replaceAll: true },
    { oldString: "b", newString: "B", replaceAll: true },
  ],
}, { tree: tree({ "a.txt": file("a\nb\na\nb\n") }) });
add("multi-crlf", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, { tree: tree({ "a.txt": file(CRLF_SRC) }) });
add("multi-bom", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, { tree: tree({ "a.txt": file(BOM_LF_SRC) }) });
add("multi-cross-file-same-content", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "A" },
    { path: "b.txt", oldString: "alpha", newString: "B" },
  ],
}, { tree: tree({ "a.txt": file(LF_SRC), "b.txt": file(LF_SRC) }) });

add("multi-stale-single", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha", newString: "ALPHA" }],
}, {
  tree: tree({ "a.txt": file(LF_SRC) }),
  setup: [recordReadOp("a.txt"), writeOp("a.txt", `${LF_SRC}// touched\n`)],
});
add("multi-stale-multi", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "one", newString: "ONE" },
  ],
}, {
  tree: twoFiles,
  setup: [recordReadOp("a.txt"), writeOp("a.txt", `${LF_SRC}// touched\n`)],
});

add("multi-rollback-second-fails", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "one", newString: "ONE" },
  ],
}, {
  tree: twoFiles,
  setup: [chmod("b.txt", 0o444)],
});
add("multi-rollback-first-fails", "multi_edit", {
  edits: [
    { path: "a.txt", oldString: "alpha", newString: "ALPHA" },
    { path: "b.txt", oldString: "one", newString: "ONE" },
  ],
}, {
  tree: twoFiles,
  setup: [chmod("a.txt", 0o444)],
});

add("multi-input-null", "multi_edit", null);
add("multi-input-not-object", "multi_edit", "nope");
add("multi-edit-entry-null", "multi_edit", { path: "a.txt", edits: [null] }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("multi-oldstring-number", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: 5, newString: "y" }],
}, { tree: tree({ "a.txt": file("5\n") }) });
add("multi-replace-all-truthy", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "a", newString: "A", replaceAll: "no" }],
}, { tree: tree({ "a.txt": file("a\na\n") }) });
add("multi-newstring-missing", "multi_edit", {
  path: "a.txt",
  edits: [{ oldString: "alpha" }],
}, { tree: tree({ "a.txt": file(LF_SRC) }) });

// ---------------------------------------------------------------------------
// delete_file
// ---------------------------------------------------------------------------

add("delete-basic", "delete_file", { path: "a.txt" }, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("delete-empty-file", "delete_file", { path: "a.txt" }, { tree: tree({ "a.txt": file("") }) });
add("delete-crlf-file", "delete_file", { path: "a.txt" }, { tree: tree({ "a.txt": file(CRLF_SRC) }) });
add("delete-binary", "delete_file", { path: "a.bin" }, { tree: tree({ "a.bin": BINARY }) });
add("delete-large-file", "delete_file", { path: "big.txt" }, { tree: tree({ "big.txt": fill(EXACT_MAX) }) });
add("delete-nested-file", "delete_file", { path: "sub/a.txt" }, {
  tree: tree({ "sub/a.txt": file(LF_SRC) }, ["sub"]),
});
add("delete-unicode-name", "delete_file", { path: "文件.txt" }, {
  tree: tree({ "文件.txt": file(LF_SRC) }),
});
add("delete-readonly-file", "delete_file", { path: "ro.txt" }, {
  tree: tree({ "ro.txt": file("x\n") }),
  setup: [chmod("ro.txt", 0o444)],
});
add("delete-missing", "delete_file", { path: "nope.txt" });
add("delete-directory", "delete_file", { path: "d" }, { tree: tree({}, ["d"]) });
add("delete-non-empty-directory", "delete_file", { path: "d" }, {
  tree: tree({ "d/a.txt": file("x") }, ["d"]),
});
add("delete-under-file", "delete_file", { path: "f.txt/x" }, { tree: tree({ "f.txt": file("x") }) });
add("delete-outside", "delete_file", { path: "../x.txt" });
add("delete-outside-allowed", "delete_file", { path: "<root>/../outside.txt" }, {
  allowOutsideWorkspace: true,
  setup: [writeOp("../outside.txt", "x\n")],
});
add("delete-empty-path", "delete_file", { path: "" });
add("delete-whitespace-path", "delete_file", { path: "   " });
add("delete-missing-arg", "delete_file", {});
add("delete-numeric-path", "delete_file", { path: 5 }, { tree: tree({ "5": file("x") }) });
add("delete-dotdot-inside", "delete_file", { path: "sub/../a.txt" }, {
  tree: tree({ "a.txt": file(LF_SRC) }, ["sub"]),
});
add("delete-absolute-inside", "delete_file", { path: "<root>/a.txt" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("delete-path-trimmed", "delete_file", { path: "  a.txt  " }, { tree: tree({ "a.txt": file("x") }) });

// ---------------------------------------------------------------------------
// move_file
// ---------------------------------------------------------------------------

add("move-rename-same-dir", "move_file", { from: "a.txt", to: "b.txt" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("move-into-new-dir", "move_file", { from: "a.txt", to: "deep/er/b.txt" }, {
  tree: tree({ "a.txt": file(LF_SRC) }),
});
add("move-into-existing-dir", "move_file", { from: "a.txt", to: "sub/b.txt" }, {
  tree: tree({ "a.txt": file(LF_SRC) }, ["sub"]),
});
add("move-crlf-content", "move_file", { from: "a.txt", to: "b.txt" }, {
  tree: tree({ "a.txt": file(CRLF_SRC) }),
});
add("move-preserves-bytes", "move_file", { from: "a.bin", to: "b.bin" }, {
  tree: tree({ "a.bin": BINARY }),
});
add("move-unicode-names", "move_file", { from: "文件.txt", to: "新文件.txt" }, {
  tree: tree({ "文件.txt": file(LF_SRC) }),
});
add("move-nested-deep", "move_file", { from: "sub/a.txt", to: "other/deep/b.txt" }, {
  tree: tree({ "sub/a.txt": file(LF_SRC) }, ["sub"]),
});
add("move-readonly-source", "move_file", { from: "ro.txt", to: "b.txt" }, {
  tree: tree({ "ro.txt": file("x\n") }),
  setup: [chmod("ro.txt", 0o444)],
});
add("move-overwrite-false-existing", "move_file", { from: "a.txt", to: "b.txt" }, {
  tree: tree({ "a.txt": file("A\n"), "b.txt": file("B\n") }),
});
add("move-overwrite-true-existing", "move_file", { from: "a.txt", to: "b.txt", overwrite: true }, {
  tree: tree({ "a.txt": file("A\n"), "b.txt": file("B\n") }),
});
add("move-overwrite-string-true", "move_file", { from: "a.txt", to: "b.txt", overwrite: "true" }, {
  tree: tree({ "a.txt": file("A\n"), "b.txt": file("B\n") }),
});
add("move-overwrite-number-one", "move_file", { from: "a.txt", to: "b.txt", overwrite: 1 }, {
  tree: tree({ "a.txt": file("A\n"), "b.txt": file("B\n") }),
});
add("move-readonly-dest-overwrite", "move_file", { from: "a.txt", to: "ro.txt", overwrite: true }, {
  tree: tree({ "a.txt": file("A\n"), "ro.txt": file("B\n") }),
  setup: [chmod("ro.txt", 0o444)],
});
add("move-source-missing", "move_file", { from: "nope.txt", to: "b.txt" });
add("move-source-directory", "move_file", { from: "d", to: "e" }, { tree: tree({}, ["d"]) });
add("move-dest-directory-no-overwrite", "move_file", { from: "a.txt", to: "d" }, {
  tree: tree({ "a.txt": file("A\n") }, ["d"]),
});
add("move-dest-directory-overwrite", "move_file", { from: "a.txt", to: "d", overwrite: true }, {
  tree: tree({ "a.txt": file("A\n") }, ["d"]),
});
add("move-outside-from", "move_file", { from: "../x.txt", to: "b.txt" });
add("move-outside-to", "move_file", { from: "a.txt", to: "../b.txt" }, {
  tree: tree({ "a.txt": file("A\n") }),
});
add("move-outside-allowed", "move_file", { from: "a.txt", to: "<root>/../outside.txt" }, {
  tree: tree({ "a.txt": file("A\n") }),
  allowOutsideWorkspace: true,
});
add("move-same-path", "move_file", { from: "a.txt", to: "a.txt" }, {
  tree: tree({ "a.txt": file("A\n") }),
});
add("move-same-path-different-spelling", "move_file", { from: "a.txt", to: "./a.txt" }, {
  tree: tree({ "a.txt": file("A\n") }),
});
add("move-empty-from", "move_file", { from: "", to: "b.txt" });
add("move-empty-to", "move_file", { from: "a.txt", to: "" });
add("move-missing-args", "move_file", {});
add("move-under-file-dest", "move_file", { from: "a.txt", to: "f.txt/b.txt" }, {
  tree: tree({ "a.txt": file("A\n"), "f.txt": file("F\n") }),
});
add("move-path-trimmed", "move_file", { from: "  a.txt  ", to: "  b.txt  " }, {
  tree: tree({ "a.txt": file("A\n") }),
});

// ---------------------------------------------------------------------------
// apply_patch
// ---------------------------------------------------------------------------

const patch = (lines) => lines.join("\n");

add("patch-add-simple", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: new.txt", "+hello", "*** End Patch", ""]),
});
add("patch-add-multiple-lines", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Add File: new.txt",
    "+one",
    "+two",
    "+three",
    "*** End Patch",
    "",
  ]),
});
add("patch-add-empty", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: new.txt", "*** End Patch", ""]),
});
add("patch-add-blank-lines", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Add File: new.txt",
    "+one",
    "",
    "+two",
    "*** End Patch",
    "",
  ]),
});
add("patch-add-into-new-dir", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: deep/er/new.txt", "+hello", "*** End Patch", ""]),
});
add("patch-add-existing", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: a.txt", "+hello", "*** End Patch", ""]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-add-under-file", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: f.txt/sub.txt", "+hello", "*** End Patch", ""]),
}, { tree: tree({ "f.txt": file("x") }) });
add("patch-two-adds", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Add File: one.txt",
    "+1",
    "*** Add File: two.txt",
    "+2",
    "*** End Patch",
    "",
  ]),
});
add("patch-add-bad-prefix", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: new.txt", "hello", "*** End Patch", ""]),
});

add("patch-update-simple", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-with-context", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    " alpha",
    "-beta",
    "+BETA",
    " gamma",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-two-hunks", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "@@",
    "-gamma",
    "+GAMMA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-three-hunks", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "@@",
    "-beta",
    "+BETA",
    "@@",
    "-gamma",
    "+GAMMA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-rstrip-context", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    " alpha   ",
    "-beta",
    "+BETA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-trim-context", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "   alpha   ",
    "-beta",
    "+BETA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-not-match", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file("one\ntwo\nthree\n") }) });
add("patch-update-not-match-no-closest", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-zzz",
    "+ZZZ",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file("one\ntwo\nthree\n") }) });
add("patch-update-hunk-no-context", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "+only-added",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-no-hunks", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Update File: a.txt", "*** End Patch", ""]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-crlf-preserved", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(CRLF_SRC) }) });
add("patch-update-no-trailing-newline", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file("alpha\nbeta") }) });
add("patch-update-cursor-advance", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-same",
    "+first",
    "@@",
    "-same",
    "+second",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file("same\nsame\nsame\n") }) });
add("patch-update-no-prefix-context", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "alpha",
    "-beta",
    "+BETA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-update-blank-context", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    " alpha",
    "",
    "-beta",
    "+BETA",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file("alpha\n\nbeta\n") }) });
add("patch-update-binary", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.bin",
    "@@",
    "-A",
    "+Z",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.bin": BINARY }) });
add("patch-update-unicode-content", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-中文",
    "+汉字",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file("中文\n第二行\n") }) });
add("patch-update-at-end-of-file", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    " gamma",
    " delta",
    "+epsilon",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });

add("patch-delete-simple", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Delete File: a.txt", "*** End Patch", ""]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-delete-missing", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Delete File: nope.txt", "*** End Patch", ""]),
});
add("patch-delete-with-hunk-lines", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Delete File: a.txt",
    "@@",
    "-alpha",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-two-deletes", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Delete File: a.txt",
    "*** Delete File: b.txt",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC), "b.txt": file("x\n") }) });

add("patch-multi-update-add-delete", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** Add File: new.txt",
    "+created",
    "*** Delete File: b.txt",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC), "b.txt": file("x\n") }) });
add("patch-multi-second-fails-nothing-written", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** Update File: b.txt",
    "@@",
    "-zzz",
    "+ZZZ",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC), "b.txt": file("x\n") }) });
add("patch-multi-add-then-update-same-file", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Add File: new.txt",
    "+created",
    "*** Update File: new.txt",
    "@@",
    "-created",
    "+changed",
    "*** End Patch",
    "",
  ]),
});
add("patch-two-updates", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-alpha",
    "+ALPHA",
    "*** Update File: b.txt",
    "@@",
    "-one",
    "+ONE",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC), "b.txt": file("one\ntwo\n") }) });

add("patch-missing-begin", "apply_patch", {
  patch: patch(["*** Update File: a.txt", "@@", "-alpha", "+ALPHA", ""]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-nested-begin", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Begin Patch",
    "*** Add File: new.txt",
    "+x",
    "*** End Patch",
    "",
  ]),
});
add("patch-unexpected-line", "apply_patch", {
  patch: patch(["*** Begin Patch", "stray line", "*** End Patch", ""]),
});
add("patch-hunk-before-header", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "-alpha",
    "*** End Patch",
    "",
  ]),
}, { tree: tree({ "a.txt": file(LF_SRC) }) });
add("patch-no-operations", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** End Patch", ""]),
});
add("patch-empty", "apply_patch", { patch: "" });
add("patch-whitespace-only", "apply_patch", { patch: "   \n\t\n" });
add("patch-missing-arg", "apply_patch", {});
add("patch-null-arg", "apply_patch", { patch: null });
add("patch-numeric-arg", "apply_patch", { patch: 5 });
add("patch-crlf-text", "apply_patch", {
  patch: ["*** Begin Patch", "*** Add File: new.txt", "+hello", "*** End Patch", ""].join("\r\n"),
});
add("patch-header-trailing-spaces", "apply_patch", {
  patch: patch([
    "*** Begin Patch   ",
    "*** Add File:  new.txt  ",
    "+hello",
    "*** End Patch  ",
    "",
  ]),
});
add("patch-path-with-spaces", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: my file.txt", "+hello", "*** End Patch", ""]),
});
add("patch-unicode-path", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: 文件.txt", "+hello", "*** End Patch", ""]),
});
add("patch-no-end-marker", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: new.txt", "+hello"]),
});
add("patch-content-after-end", "apply_patch", {
  patch: patch([
    "*** Begin Patch",
    "*** Add File: new.txt",
    "+hello",
    "*** End Patch",
    "*** Add File: ignored.txt",
    "+nope",
    "",
  ]),
});
add("patch-outside", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: ../x.txt", "+hello", "*** End Patch", ""]),
});
add("patch-outside-allowed", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Add File: ../outside.txt", "+hello", "*** End Patch", ""]),
}, { allowOutsideWorkspace: true });
add("patch-directory-target", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Update File: d", "@@", "-x", "+y", "*** End Patch", ""]),
}, { tree: tree({}, ["d"]) });
add("patch-delete-directory", "apply_patch", {
  patch: patch(["*** Begin Patch", "*** Delete File: d", "*** End Patch", ""]),
}, { tree: tree({}, ["d"]) });

// ---------------------------------------------------------------------------
// 未知工具
// ---------------------------------------------------------------------------

add("unknown-tool", "nope", { path: "a.txt" });

// ---------------------------------------------------------------------------
// write / record
// ---------------------------------------------------------------------------

function expandInput(value) {
  if (Array.isArray(value)) return value.map(expandInput);
  if (value && typeof value === "object") {
    if (value.$repeat) return value.$repeat.unit.repeat(value.$repeat.times);
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, expandInput(item)]),
    );
  }
  return value;
}

/** 在对象里替换 `<root>`：必须先替换再序列化，否则 Windows 的反斜杠会把 JSON 字符串打坏。 */
function substituteDeep(value, root) {
  if (typeof value === "string") return value.split(ROOT_PLACEHOLDER).join(root);
  if (Array.isArray(value)) return value.map((item) => substituteDeep(item, root));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, substituteDeep(item, root)]),
    );
  }
  return value;
}

function decodeFileSpec(spec) {
  if (typeof spec === "string") return Buffer.from(spec, "base64");
  if (spec && spec.$fill) return Buffer.alloc(spec.$fill.size, spec.$fill.byte);
  throw new Error(`无法识别的文件规格：${JSON.stringify(spec)}`);
}

function encodeBytes(buffer) {
  if (buffer.length >= FILL_THRESHOLD && buffer.every((byte) => byte === buffer[0])) {
    return { $fill: { byte: buffer[0], size: buffer.length } };
  }
  return buffer.toString("base64");
}

async function materialize(root, spec) {
  for (const relative of spec.dirs ?? []) {
    await mkdir(path.join(root, relative), { recursive: true });
  }
  for (const [relative, content] of Object.entries(spec.files ?? {})) {
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    await writeFile(target, decodeFileSpec(content));
  }
}

async function applySetupOp(root, op) {
  const target = path.join(root, op.path);
  switch (op.op) {
    case "chmod":
      await fs.chmod(target, op.mode);
      return;
    case "mkdir":
      await mkdir(target, { recursive: true });
      return;
    case "recordRead":
      recordRead(target);
      return;
    case "write":
      await mkdir(path.dirname(target), { recursive: true });
      await writeFile(target, Buffer.from(op.base64, "base64"));
      return;
    default:
      throw new Error(`未知的 setup 操作：${op.op}`);
  }
}

/** 请求之后的文件树：目录清单 + 每个文件的原始字节。 */
async function readTree(root) {
  const dirs = [];
  const files = {};
  const walk = async (dir, prefix) => {
    let entries;
    try {
      entries = await readdir(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const item of entries) {
      const relative = prefix ? `${prefix}/${item.name}` : item.name;
      const full = path.join(dir, item.name);
      if (item.isDirectory()) {
        dirs.push(relative);
        await walk(full, relative);
        continue;
      }
      if (item.isSymbolicLink()) {
        files[relative] = { $symlink: await readlink(full) };
        continue;
      }
      files[relative] = encodeBytes(await readFile(full));
    }
  };
  await walk(root, "");
  dirs.sort();
  const sortedFiles = Object.fromEntries(
    Object.keys(files)
      .sort()
      .map((key) => [key, files[key]]),
  );
  return { dirs, files: sortedFiles };
}

function normalize(text, root) {
  return text.split(root).join(ROOT_PLACEHOLDER);
}

async function writeFixtures() {
  await mkdir(fixturesDir, { recursive: true });
  await writeFile(
    casesPath,
    `${JSON.stringify({ rootPlaceholder: ROOT_PLACEHOLDER, fillThreshold: FILL_THRESHOLD, cases }, null, 2)}\n`,
    "utf8",
  );
  const byTool = {};
  for (const item of cases) byTool[item.tool] = (byTool[item.tool] ?? 0) + 1;
  console.log(`wrote ${cases.length} tool-write cases to ${path.relative(repoRoot, casesPath)}`);
  console.log(JSON.stringify(byTool));
}

async function record() {
  const table = JSON.parse(await readFile(casesPath, "utf8"));
  await rm(recordingsDir, { recursive: true, force: true });
  await mkdir(recordingsDir, { recursive: true });

  const base = await mkdtemp(path.join(os.tmpdir(), "meow-tool-write-"));
  try {
    for (const testCase of table.cases) {
      const holder = path.join(base, testCase.name);
      const root = path.join(holder, "ws");
      await mkdir(root, { recursive: true });
      const realRoot = await fs.realpath(root);
      try {
        await materialize(realRoot, testCase.tree ?? {});
        for (const op of testCase.setup ?? []) await applySetupOp(realRoot, op);

        const input = expandInput(substituteDeep(testCase.input, realRoot));
        const result = await executeTool(testCase.tool, input, realRoot, {
          allowOutsideWorkspace: testCase.allowOutsideWorkspace === true,
        });

        const keys = Object.keys(result).sort().join(",");
        if (keys !== "ok,output") {
          throw new Error(`${testCase.name}: ToolResult 出现了契约之外的字段：${keys}`);
        }

        await writeFile(
          path.join(recordingsDir, `${testCase.name}.json`),
          `${JSON.stringify(
            {
              name: testCase.name,
              tool: testCase.tool,
              result: { output: normalize(result.output, realRoot), ok: result.ok },
              tree: await readTree(realRoot),
            },
            null,
            2,
          )}\n`,
          "utf8",
        );
      } finally {
        // 只读文件 / 只读目录会挡住 rm，先把权限放回去
        await restorePermissions(realRoot);
        await rm(holder, { recursive: true, force: true });
      }
    }
  } finally {
    await rm(base, { recursive: true, force: true });
  }
  console.log(`recorded ${table.cases.length} tool-write cases into ${path.relative(repoRoot, recordingsDir)}`);
}

/** 清理前把只读位放回去，否则 Windows 上 `rm -r` 会失败。 */
async function restorePermissions(root) {
  let entries;
  try {
    entries = await readdir(root, { withFileTypes: true });
  } catch {
    return;
  }
  for (const item of entries) {
    const full = path.join(root, item.name);
    if (item.isDirectory()) {
      await restorePermissions(full);
      continue;
    }
    try {
      await fs.chmod(full, 0o644);
    } catch {
      /* 已经删掉或不存在 */
    }
  }
}

const command = process.argv[2];
if (command === "write") {
  await writeFixtures();
} else if (command === "record") {
  await record();
} else {
  console.error("usage: node scripts/rust-tool-write-contract.mjs <write|record>");
  process.exitCode = 1;
}
