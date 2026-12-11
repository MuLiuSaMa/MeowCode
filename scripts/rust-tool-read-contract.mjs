#!/usr/bin/env node
/**
 * 只读文件工具的契约 fixtures（`meowcode-rs/fixtures/tool-read/`）。
 *
 *   node scripts/rust-tool-read-contract.mjs record   用 Node 的 executeTool / searchGlob / searchGrep 跑矩阵
 *   node scripts/rust-tool-read-contract.mjs check    重跑并与 expected.json 比对
 *
 * 三条录制纪律（踩过的坑）：
 * - 每个用例独占一个临时工作区：read-state 是模块级 Map，产物目录也会自我增殖；
 * - `spilled` 与落盘文件名带时间戳 + 随机后缀，比对前统一归一化；
 * - 绝对路径（allowOutsideWorkspace / 越界回显）按各自的工作区根归一化，否则换台机器就红。
 *
 * ripgrep 路径固定成 `@vscode/ripgrep` 解析出的那一份，并写进 fixture 的 meta，
 * Rust 侧据此设置 MEOWCODE_RIPGREP_PATH —— 两边必须是同一个二进制。
 */
import { createHash } from "node:crypto";
import { promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tool-read");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const ripgrepModule = await import("@vscode/ripgrep");
process.env.MEOWCODE_RIPGREP_PATH = ripgrepModule.rgPath;

// rg 的并行遍历让「多文件命中」的输出顺序不稳定（Node 生产环境本来就这样），
// 逐字节契约没法钉。录制与比对都在 RIPGREP_CONFIG_PATH 指向的 `--sort=path` 下跑：
// 两边环境完全一致，移植代码本身不传这个参数。
const ripgrepConfig = path.join(os.tmpdir(), `meow-tool-read-rg-${process.pid}.conf`);
await fs.writeFile(ripgrepConfig, "--sort=path\n", "utf8");
process.env.RIPGREP_CONFIG_PATH = ripgrepConfig;

const { executeTool } = await load("dist/agent/tools.js");
const { searchGlob, searchGrep } = await load("dist/agent/search.js");
const readState = await load("dist/agent/read-state.js");

const TOOL_OUTPUT_DIR = ".meowcode/tool-output";

// ---------------------------------------------------------------------------
// 归一化
// ---------------------------------------------------------------------------
const ARTIFACT_RE =
  /\.meowcode\/tool-output\/([A-Za-z0-9_]+)-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z-[0-9a-f]{8}\.log/g;

function normalizeArtifacts(text) {
  return text.replace(ARTIFACT_RE, `${TOOL_OUTPUT_DIR}/$1-<STAMP>-<ID>.log`);
}

function normalizeRoots(text, roots) {
  let out = text;
  for (const [needle, placeholder] of roots) {
    if (!needle) continue;
    // 归一化发生在 JSON.stringify 之后：字符串里的反斜杠是双写的，必须先试这个形态
    const variants = [
      needle.replace(/\\/g, "\\\\"),
      needle,
      needle.replace(/\\/g, "/"),
      needle.replace(/\//g, "\\"),
    ];
    for (const variant of variants) {
      if (variant) out = out.split(variant).join(placeholder);
    }
  }
  return out;
}

const sha256 = (buffer) => createHash("sha256").update(buffer).digest("hex");

// ---------------------------------------------------------------------------
// 工作区描述（Rust 侧逐字复刻同一份生成器）
// ---------------------------------------------------------------------------
const TINY_PNG_BASE64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

const WORKSPACES = {
  empty: { files: [] },

  dirBasic: {
    files: [
      { path: "a.txt", text: "alpha\n" },
      { path: "b.md", text: "# title\n" },
      { path: "sub", dir: true },
      { path: "sub/c.txt", text: "nested\n" },
      { path: "sub/deep", dir: true },
      { path: "sub/deep/d.txt", text: "deep\n" },
    ],
  },

  dirSortedNames: {
    files: [
      { path: "_x", text: "1" },
      { path: "-y", text: "1" },
      { path: ".hidden", text: "1" },
      { path: "#h", text: "1" },
      { path: "~t", text: "1" },
      { path: "$d", text: "1" },
      { path: "1", text: "1" },
      { path: "10", text: "1" },
      { path: "2", text: "1" },
      { path: "a", text: "1" },
      { path: "b", text: "1" },
      { path: "Z", text: "1" },
      { path: "a b", text: "1" },
      { path: "a_b", text: "1" },
      { path: "alpha", text: "1" },
      { path: "beta", text: "1" },
      { path: "zeta-dir", dir: true },
    ],
  },

  dirIgnored: {
    files: [
      { path: "keep.txt", text: "keep\n" },
      { path: "also.txt", text: "also\n" },
      { path: ".git", dir: true },
      { path: ".git/HEAD", text: "ref\n" },
      { path: ".hg", dir: true },
      { path: ".svn", dir: true },
      { path: ".meowcode", dir: true },
      { path: "node_modules", dir: true },
      { path: "node_modules/pkg/index.js", text: "x\n" },
      { path: "dist", dir: true },
      { path: "build", dir: true },
      { path: "out", dir: true },
      { path: ".venv", dir: true },
      { path: "venv", dir: true },
      { path: "__pycache__", dir: true },
      { path: "target", dir: true },
      { path: ".next", dir: true },
      { path: ".turbo", dir: true },
      { path: ".cache", dir: true },
    ],
  },

  dirCjk: {
    files: [{ path: "中文.txt", text: "中文内容\n" }],
  },

  dirMany500: {
    files: [],
    generate: [{ dir: "many", count: 500, name: "f{i}.txt", content: "x" }],
  },

  dirMany501: {
    files: [],
    generate: [{ dir: "many", count: 501, name: "f{i}.txt", content: "x" }],
  },

  dirLongNames: {
    files: [],
    generate: [
      {
        dir: "long",
        count: 120,
        name: "a-rather-long-entry-name-number-{i}-padding-padding-padding-padding.txt",
        content: "x",
      },
    ],
  },

  readBasic: {
    files: [
      { path: "empty.txt", text: "" },
      { path: "one.txt", text: "single line no newline" },
      { path: "trailing.txt", text: "a\nb\n" },
      { path: "crlf.txt", text: "a\r\nb\r\nc\r\n" },
      { path: "mixed-eol.txt", text: "a\r\nb\nc\r\n" },
      { path: "cjk.txt", text: "中文内容\n第二行\n第三行\n" },
      { path: "emoji.txt", text: "😀\n😀😀\n中😀文\n" },
      { path: "longline.txt", text: "x".repeat(30_000) + "\nsecond\n" },
      { path: "tabs.txt", text: "a\tb\n\tc\n" },
      { path: "bom.txt", text: "\uFEFFwith bom\n" },
      { path: "blank-lines.txt", text: "\n\n\n" },
      { path: "nul-at-0.bin", base64: Buffer.from([0, 1, 2, 3]).toString("base64") },
      { path: "nul-at-4095.bin", base64: Buffer.concat([Buffer.alloc(4095, 0x61), Buffer.from([0])]).toString("base64") },
      { path: "nul-at-4096.bin", base64: Buffer.concat([Buffer.alloc(4096, 0x61), Buffer.from([0, 0x62])]).toString("base64") },
      { path: "gbk.txt", base64: Buffer.from([0xd6, 0xd0, 0xce, 0xc4, 0x0a]).toString("base64") },
      { path: "lone-surrogate-ish.txt", base64: Buffer.from([0x61, 0xed, 0xa0, 0x80, 0x62]).toString("base64") },
      { path: "a-dir", dir: true },
      { path: "lines40.txt", lines: { count: 40, template: "line {i}", trailingNewline: false } },
      { path: "lines400.txt", lines: { count: 400, template: "row {i}", trailingNewline: true } },
      { path: "lines401.txt", lines: { count: 401, template: "row {i}", trailingNewline: true } },
      { path: "lines900.txt", lines: { count: 900, template: "row {i} 内容", trailingNewline: true } },
      { path: "big-tokens.txt", lines: { count: 900, template: "a-very-long-line-of-content-number-{i}-padding-padding-padding-padding-padding-padding", trailingNewline: true } },
      { path: "tail-heavy.txt", lines: { count: 300, template: "t{i}", trailingNewline: true } },
      { path: "inside-out", dir: true },
      { path: "inside-out/keep.txt", text: "keep\n" },
    ],
  },

  readSizes: {
    files: [
      { path: "exact.bin", repeat: { unit: "a", times: 4 * 1024 * 1024 } },
      { path: "plus1.bin", repeat: { unit: "a", times: 4 * 1024 * 1024 + 1 } },
      { path: "plus2.bin", repeat: { unit: "a", times: 4 * 1024 * 1024 + 2 } },
      { path: "cut-multibyte.txt", repeat: { unit: "a", times: 4 * 1024 * 1024 } },
    ],
  },

  readImages: {
    files: [
      { path: "tiny.png", base64: TINY_PNG_BASE64 },
      { path: "tiny.PNG", base64: TINY_PNG_BASE64 },
      { path: "tiny.jpg", base64: TINY_PNG_BASE64 },
      { path: "tiny.jpeg", base64: TINY_PNG_BASE64 },
      { path: "tiny.webp", base64: TINY_PNG_BASE64 },
      { path: "tiny.gif", base64: TINY_PNG_BASE64 },
      { path: "not-image.txt", text: "plain\n" },
      { path: "missing.png", skip: true },
      { path: "big.png", repeat: { unit: "a", times: 4 * 1024 * 1024 + 1 } },
      { path: "exact-limit.png", repeat: { unit: "a", times: 4 * 1024 * 1024 } },
    ],
  },

  readArtifact: {
    files: [
      {
        path: ".meowcode/tool-output/read_file-2026-01-01T00-00-00-000Z-deadbeef.log",
        lines: { count: 900, template: "artifact line {i}", trailingNewline: true },
      },
      { path: "plain.txt", text: "plain\n" },
    ],
  },

  readMany: {
    files: [
      { path: "a.txt", text: "alpha\nbeta\n" },
      { path: "b.txt", text: "gamma\ndelta\n" },
      { path: "c.txt", text: "epsilon\n" },
      { path: "empty.txt", text: "" },
      { path: "binary.bin", base64: Buffer.from([0, 1, 2]).toString("base64") },
      { path: "not-utf8.txt", base64: Buffer.from([0xd6, 0xd0]).toString("base64") },
      { path: "dir", dir: true },
      { path: "pic.png", base64: TINY_PNG_BASE64 },
      { path: "doc.pdf", base64: Buffer.from("%PDF-1.4\n").toString("base64") },
      { path: "long.txt", lines: { count: 900, template: "long line {i}", trailingNewline: true } },
      { path: "wide.txt", lines: { count: 300, template: "w{i}-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding", trailingNewline: true } },
      { path: "same.txt", text: "alpha\nbeta\n" },
      { path: " spaced.txt", text: "spaced\n" },
      { path: "中.txt", text: "中文\n" },
    ],
    generate: [{ dir: "batch", count: 14, name: "n{i}.txt", content: "content {i}\n" }],
  },

  searchTree: {
    files: [
      { path: "alpha.ts", text: "export const alpha = 1;\nconst needle = 'needle';\n// tail\n" },
      { path: "beta.ts", text: "const beta = 2;\nneedle again\nneedle twice\n" },
      { path: "gamma.md", text: "# gamma\n\nneedle in markdown\n" },
      { path: "sub/deep.ts", text: "deep needle\n" },
      { path: "sub/other.ts", text: "no match here\n" },
      { path: "notes.txt", text: "中文 needle 内容\n第二行\n" },
      { path: "minified.js", text: `var x=${"y".repeat(900)};needle;\n` },
      { path: "node_modules/pkg/index.js", text: "needle in node_modules\n" },
      { path: "dist/bundle.js", text: "needle in dist\n" },
      { path: ".git/config", text: "needle in git\n" },
      { path: "target/out.txt", text: "needle in target\n" },
    ],
    generate: [
      { dir: "wide", count: 400, name: "w{i}-a-fairly-long-file-name-for-token-budget.ts", content: "needle\n" },
    ],
  },
};

function materialise(entry, root) {
  const target = path.join(root, entry.path.split("/").join(path.sep));
  if (entry.dir) {
    return fs.mkdir(target, { recursive: true });
  }
  if (entry.skip) return Promise.resolve(); // 占位：故意不创建
  return fs.mkdir(path.dirname(target), { recursive: true }).then(() => {
    if (typeof entry.text === "string") return fs.writeFile(target, entry.text, "utf8");
    if (typeof entry.base64 === "string") return fs.writeFile(target, Buffer.from(entry.base64, "base64"));
    if (entry.repeat) return fs.writeFile(target, entry.repeat.unit.repeat(entry.repeat.times), "utf8");
    if (entry.lines) {
      const body = Array.from({ length: entry.lines.count }, (_, index) =>
        entry.lines.template.replaceAll("{i}", String(index + 1)),
      ).join("\n");
      return fs.writeFile(target, entry.lines.trailingNewline ? `${body}\n` : body, "utf8");
    }
    throw new Error(`unknown workspace entry: ${JSON.stringify(entry)}`);
  });
}

async function buildWorkspace(name, root) {
  const spec = WORKSPACES[name];
  if (!spec) throw new Error(`unknown workspace: ${name}`);
  await fs.mkdir(root, { recursive: true });
  for (const entry of spec.files ?? []) await materialise(entry, root);
  for (const group of spec.generate ?? []) {
    const dir = path.join(root, group.dir.split("/").join(path.sep));
    await fs.mkdir(dir, { recursive: true });
    for (let index = 1; index <= group.count; index += 1) {
      const fileName = group.name.replaceAll("{i}", String(index));
      await fs.writeFile(path.join(dir, fileName), group.content, "utf8");
    }
  }
}

async function walk(root) {
  const entries = [];
  const artifacts = [];
  const stack = [""];
  while (stack.length) {
    const relative = stack.pop();
    const absolute = path.join(root, relative);
    const dirents = await fs.readdir(absolute, { withFileTypes: true });
    for (const dirent of dirents) {
      const child = relative ? `${relative}/${dirent.name}` : dirent.name;
      if (dirent.isDirectory()) {
        entries.push(child);
        stack.push(child);
        continue;
      }
      if (child.startsWith(`${TOOL_OUTPUT_DIR}/`)) {
        const buffer = await fs.readFile(path.join(root, child.split("/").join(path.sep)));
        const tool = child.slice(TOOL_OUTPUT_DIR.length + 1).split("-")[0];
        artifacts.push({
          tool,
          size: buffer.length,
          sha256: sha256(buffer),
          ...(buffer.length <= 4096 ? { content: buffer.toString("utf8") } : {}),
        });
        continue;
      }
      entries.push(child);
    }
  }
  entries.sort();
  artifacts.sort((left, right) =>
    left.tool === right.tool ? left.sha256.localeCompare(right.sha256) : left.tool.localeCompare(right.tool),
  );
  return { entries, artifacts };
}

// ---------------------------------------------------------------------------
// 注入的回调桩（Rust 侧按同名桩复刻）
// ---------------------------------------------------------------------------
const SHRINK_STUBS = {
  "ok-dims": async () => ({
    ok: true,
    data: "c2hydW5r",
    mimeType: "image/jpeg",
    width: 800,
    height: 600,
    bytes: 1_048_576,
    originalWidth: 3200,
    originalHeight: 2400,
  }),
  "ok-small": async () => ({
    ok: true,
    data: "c21hbGw=",
    mimeType: "image/png",
    width: 100,
    height: 80,
    bytes: 2048,
    originalWidth: 100,
    originalHeight: 80,
  }),
  "ok-nodims": async () => ({ ok: true, data: "bm9kaW1z", mimeType: "image/webp", bytes: 2_097_152 }),
  "ok-zero-dims": async () => ({
    ok: true,
    data: "emVybw==",
    mimeType: "image/gif",
    width: 0,
    height: 0,
    bytes: 0,
    originalWidth: 0,
    originalHeight: 0,
  }),
  "ok-edge": async () => ({
    ok: true,
    data: "ZWRnZQ==",
    mimeType: "image/png",
    width: 1568,
    height: 1568,
    bytes: 3_145_728,
    originalWidth: 4000,
    originalHeight: 1568,
  }),
  fail: async () => ({ ok: false, error: "decoder unavailable" }),
  throw: async () => {
    throw new Error("nativeImage crashed");
  },
};

const COVERAGE_STUBS = {
  "always-true": async () => true,
  "always-false": async () => false,
  "only-a": async (target) => target === "a.txt",
  throw: async () => {
    throw new Error("coverage store exploded");
  },
};

function buildOptions(options, extraRoots) {
  const built = {};
  if (options.allowOutsideWorkspace) built.allowOutsideWorkspace = true;
  if (options.extraReadRoots) built.extraReadRoots = extraRoots;
  if (options.vision) built.vision = true;
  if (options.pdfDocuments) built.pdfDocuments = true;
  if (options.shrinkImage) built.shrinkImage = SHRINK_STUBS[options.shrinkImage];
  if (options.readCoverage) built.readCoverage = COVERAGE_STUBS[options.readCoverage];
  return built;
}

// ---------------------------------------------------------------------------
// 用例矩阵
// ---------------------------------------------------------------------------
const cases = [];
const add = (entry) => cases.push(entry);

const tool = (id, workspace, name, input, options = {}) =>
  add({ id, op: "tool", workspace, tool: name, input, options });

// ---- list_dir ----
tool("list_dir/empty", "empty", "list_dir", { path: "." });
tool("list_dir/empty-missing-path", "empty", "list_dir", {});
tool("list_dir/basic-dot", "dirBasic", "list_dir", { path: "." });
tool("list_dir/basic-sub", "dirBasic", "list_dir", { path: "sub" });
tool("list_dir/basic-sub-slash", "dirBasic", "list_dir", { path: "sub/" });
tool("list_dir/basic-sub-backslash", "dirBasic", "list_dir", { path: "sub\\" });
tool("list_dir/basic-dot-slash", "dirBasic", "list_dir", { path: "./sub" });
tool("list_dir/basic-deep", "dirBasic", "list_dir", { path: "sub/deep" });
tool("list_dir/basic-updown", "dirBasic", "list_dir", { path: "sub/../sub" });
tool("list_dir/sorted-names", "dirSortedNames", "list_dir", { path: "." });
tool("list_dir/ignored", "dirIgnored", "list_dir", { path: "." });
tool("list_dir/ignored-only", "dirIgnored", "list_dir", { path: "node_modules" });
tool("list_dir/cjk-single", "dirCjk", "list_dir", { path: "." });
tool("list_dir/exactly-500", "dirMany500", "list_dir", { path: "many" });
tool("list_dir/over-500", "dirMany501", "list_dir", { path: "many" });
tool("list_dir/token-budget", "dirLongNames", "list_dir", { path: "long" });
tool("list_dir/missing-dir", "dirBasic", "list_dir", { path: "nope" });
tool("list_dir/on-a-file", "dirBasic", "list_dir", { path: "a.txt" });
tool("list_dir/outside", "dirBasic", "list_dir", { path: "../outside" });
tool("list_dir/outside-allowed", "dirBasic", "list_dir", { path: "../outside" }, {
  allowOutsideWorkspace: true,
});
tool("list_dir/absolute-inside", "dirBasic", "list_dir", { path: "sub" });
tool("list_dir/root", "dirBasic", "list_dir", { path: "sub/deep/../.." });
tool("list_dir/empty-string-path", "dirBasic", "list_dir", { path: "" });
tool("list_dir/number-path", "dirBasic", "list_dir", { path: 42 });
tool("list_dir/extra-read-root", "dirBasic", "list_dir", { path: "." }, {
  extraReadRoots: ["."],
});

// ---- read_file：基础文本 ----
for (const target of [
  "empty.txt",
  "one.txt",
  "trailing.txt",
  "crlf.txt",
  "mixed-eol.txt",
  "cjk.txt",
  "emoji.txt",
  "tabs.txt",
  "bom.txt",
  "blank-lines.txt",
  "lines40.txt",
  "lines400.txt",
  "lines401.txt",
  "longline.txt",
]) {
  tool(`read_file/${target}`, "readBasic", "read_file", { path: target });
}
tool("read_file/missing", "readBasic", "read_file", { path: "nope.txt" });
tool("read_file/directory", "readBasic", "read_file", { path: "a-dir" });
tool("read_file/binary", "readBasic", "read_file", { path: "nul-at-0.bin" });
tool("read_file/binary-at-4095", "readBasic", "read_file", { path: "nul-at-4095.bin" });
tool("read_file/binary-at-4096", "readBasic", "read_file", { path: "nul-at-4096.bin" });
tool("read_file/not-utf8", "readBasic", "read_file", { path: "gbk.txt" });
tool("read_file/lone-surrogate", "readBasic", "read_file", { path: "lone-surrogate-ish.txt" });
tool("read_file/outside", "readBasic", "read_file", { path: "../outside.txt" });
tool("read_file/outside-allowed", "readBasic", "read_file", { path: "../outside.txt" }, {
  allowOutsideWorkspace: true,
});
tool("read_file/no-path", "readBasic", "read_file", {});
tool("read_file/null-path", "readBasic", "read_file", { path: null });
tool("read_file/number-path", "readBasic", "read_file", { path: 7 });
tool("read_file/absolute-outside-allowed", "readBasic", "read_file", { path: "a.txt" }, {
  allowOutsideWorkspace: true,
});

// ---- read_file：offset / limit ----
for (const offset of [undefined, 1, 2, 0, -1, 3, 39, 41, 400, 5000, "3", "abc", null, true]) {
  for (const limit of [undefined, 1, 5, 400, 0, -3, "4", null]) {
    const input = { path: "lines40.txt" };
    if (offset !== undefined) input.offset = offset;
    if (limit !== undefined) input.limit = limit;
    tool(`read_file/offset-${String(offset)}-limit-${String(limit)}`, "readBasic", "read_file", input);
  }
}
for (const offset of [1, 100, 250, 299, 300, 900, 901]) {
  tool(`read_file/offset-on-900-${offset}`, "readBasic", "read_file", {
    path: "lines900.txt",
    offset,
  });
}

// ---- read_file：尺寸边界 ----
for (const target of ["exact.bin", "plus1.bin", "plus2.bin", "cut-multibyte.txt"]) {
  tool(`read_file/size-${target}`, "readSizes", "read_file", { path: target });
}

// ---- read_file：超长文件落盘 ----
tool("read_file/spill-default", "readBasic", "read_file", { path: "lines900.txt" });
tool("read_file/spill-with-limit", "readBasic", "read_file", { path: "lines900.txt", limit: 50 });
tool("read_file/spill-with-offset", "readBasic", "read_file", { path: "lines900.txt", offset: 200 });
tool("read_file/spill-offset-near-end", "readBasic", "read_file", {
  path: "lines900.txt",
  offset: 880,
});
tool("read_file/spill-big-tokens", "readBasic", "read_file", { path: "big-tokens.txt" });
tool("read_file/spill-tail-heavy", "readBasic", "read_file", { path: "tail-heavy.txt" });
tool("read_file/spill-tail-heavy-offset", "readBasic", "read_file", {
  path: "tail-heavy.txt",
  offset: 280,
});
tool("read_file/spill-limit-1", "readBasic", "read_file", { path: "lines900.txt", limit: 1 });
tool("read_file/no-spill-inside-tool-output", "readArtifact", "read_file", {
  path: ".meowcode/tool-output/read_file-2026-01-01T00-00-00-000Z-deadbeef.log",
});
tool("read_file/spill-then-read-artifact", "readArtifact", "read_file", { path: "plain.txt" });

// ---- read_file：图片 ----
for (const target of ["tiny.png", "tiny.PNG", "tiny.jpg", "tiny.jpeg", "tiny.webp", "tiny.gif"]) {
  tool(`read_file/image-vision-${target}`, "readImages", "read_file", { path: target }, { vision: true });
  tool(`read_file/image-no-vision-${target}`, "readImages", "read_file", { path: target });
}
tool("read_file/image-missing", "readImages", "read_file", { path: "missing.png" }, { vision: true });
tool("read_file/image-not-an-image", "readImages", "read_file", { path: "not-image.txt" }, {
  vision: true,
});
for (const stub of ["ok-dims", "ok-small", "ok-nodims", "ok-zero-dims", "ok-edge", "fail", "throw"]) {
  tool(`read_file/image-small-shrink-${stub}`, "readImages", "read_file", { path: "tiny.png" }, {
    vision: true,
    shrinkImage: stub,
  });
  tool(`read_file/image-oversized-${stub}`, "readImages", "read_file", { path: "big.png" }, {
    vision: true,
    shrinkImage: stub,
  });
}
tool("read_file/image-oversized-no-shrink", "readImages", "read_file", { path: "big.png" }, {
  vision: true,
});
tool("read_file/image-exact-limit", "readImages", "read_file", { path: "exact-limit.png" }, {
  vision: true,
});
tool("read_file/image-exact-limit-shrink", "readImages", "read_file", { path: "exact-limit.png" }, {
  vision: true,
  shrinkImage: "ok-small",
});

// ---- read_many ----
tool("read_many/empty-array", "readMany", "read_many", { paths: [] });
tool("read_many/missing-paths", "readMany", "read_many", {});
tool("read_many/non-array", "readMany", "read_many", { paths: "a.txt" });
tool("read_many/null-paths", "readMany", "read_many", { paths: null });
tool("read_many/single", "readMany", "read_many", { paths: ["a.txt"] });
tool("read_many/two", "readMany", "read_many", { paths: ["a.txt", "b.txt"] });
tool("read_many/three", "readMany", "read_many", { paths: ["a.txt", "b.txt", "c.txt"] });
tool("read_many/duplicates", "readMany", "read_many", { paths: ["a.txt", "a.txt", "b.txt"] });
tool("read_many/normalised-duplicates", "readMany", "read_many", {
  paths: ["a.txt", "./a.txt", "sub/../a.txt"],
});
tool("read_many/whitespace", "readMany", "read_many", { paths: ["  a.txt  ", "", "   "] });
tool("read_many/non-string-entries", "readMany", "read_many", {
  paths: [1, null, true, { a: 1 }, "a.txt"],
});
tool("read_many/empty-file", "readMany", "read_many", { paths: ["empty.txt"] });
tool("read_many/missing-file", "readMany", "read_many", { paths: ["nope.txt"] });
tool("read_many/directory", "readMany", "read_many", { paths: ["dir"] });
tool("read_many/binary", "readMany", "read_many", { paths: ["binary.bin"] });
tool("read_many/not-utf8", "readMany", "read_many", { paths: ["not-utf8.txt"] });
tool("read_many/image", "readMany", "read_many", { paths: ["pic.png"] });
tool("read_many/pdf", "readMany", "read_many", { paths: ["doc.pdf"] });
tool("read_many/outside", "readMany", "read_many", { paths: ["../outside.txt"] });
tool("read_many/outside-allowed", "readMany", "read_many", { paths: ["../outside.txt"] }, {
  allowOutsideWorkspace: true,
});
tool("read_many/mixed-failures", "readMany", "read_many", {
  paths: ["a.txt", "nope.txt", "binary.bin", "dir", "pic.png", "doc.pdf", "b.txt"],
});
tool("read_many/limit-1", "readMany", "read_many", { paths: ["a.txt", "b.txt"], limit: 1 });
tool("read_many/limit-0", "readMany", "read_many", { paths: ["a.txt", "b.txt"], limit: 0 });
tool("read_many/limit-string", "readMany", "read_many", { paths: ["a.txt", "b.txt"], limit: "2" });
tool("read_many/limit-negative", "readMany", "read_many", { paths: ["a.txt", "b.txt"], limit: -4 });
tool("read_many/limit-nan", "readMany", "read_many", { paths: ["a.txt", "b.txt"], limit: "abc" });
tool("read_many/limit-null", "readMany", "read_many", { paths: ["a.txt", "b.txt"], limit: null });
tool("read_many/long-file", "readMany", "read_many", { paths: ["long.txt"] });
tool("read_many/wide-file", "readMany", "read_many", { paths: ["wide.txt"] });
tool("read_many/over-limit-14", "readMany", "read_many", {
  paths: Array.from({ length: 14 }, (_, index) => `batch/n${index + 1}.txt`),
});
tool("read_many/over-limit-20", "readMany", "read_many", {
  paths: Array.from({ length: 20 }, (_, index) => `batch/n${index + 1}.txt`),
});
tool("read_many/budget-exhausted", "readMany", "read_many", {
  paths: ["long.txt", "wide.txt", "long.txt", "wide.txt", "a.txt", "b.txt", "c.txt"],
});
tool("read_many/budget-exhausted-short", "readMany", "read_many", {
  paths: ["wide.txt", "wide.txt", "a.txt"],
});
tool("read_many/cjk", "readMany", "read_many", { paths: ["中.txt"] });
tool("read_many/coverage-true", "readMany", "read_many", { paths: ["a.txt", "b.txt"] }, {
  readCoverage: "always-true",
});
tool("read_many/coverage-false", "readMany", "read_many", { paths: ["a.txt", "b.txt"] }, {
  readCoverage: "always-false",
});
tool("read_many/coverage-only-a", "readMany", "read_many", { paths: ["a.txt", "b.txt"] }, {
  readCoverage: "only-a",
});
tool("read_many/coverage-throw", "readMany", "read_many", { paths: ["a.txt", "b.txt"] }, {
  readCoverage: "throw",
});
tool("read_many/extra-read-root", "readMany", "read_many", { paths: ["a.txt"] }, {
  extraReadRoots: ["."],
});

// ---- glob（executeTool：过 degradeStructuredOutput）----
const GLOB_PATTERNS = ["*.ts", "**/*.ts", "*.md", "sub/*", "nope-*", "*", "**/*", "deep.ts"];
for (const pattern of GLOB_PATTERNS) {
  tool(`glob/${pattern.replace(/[^a-z0-9]+/gi, "-")}`, "searchTree", "glob", { pattern });
}
tool("glob/empty-pattern", "searchTree", "glob", { pattern: "" });
tool("glob/whitespace-pattern", "searchTree", "glob", { pattern: "   " });
tool("glob/missing-pattern", "searchTree", "glob", {});
tool("glob/null-pattern", "searchTree", "glob", { pattern: null });
tool("glob/number-pattern", "searchTree", "glob", { pattern: 12 });
tool("glob/subdir-target", "searchTree", "glob", { pattern: "*.ts", path: "sub" });
tool("glob/missing-target", "searchTree", "glob", { pattern: "*.ts", path: "nope" });
tool("glob/outside-target", "searchTree", "glob", { pattern: "*.ts", path: "../outside" });
tool("glob/outside-allowed", "searchTree", "glob", { pattern: "*.ts", path: "../outside" }, {
  allowOutsideWorkspace: true,
});
tool("glob/ignored-node-modules", "searchTree", "glob", { pattern: "**/index.js" });
tool("glob/ignored-dist", "searchTree", "glob", { pattern: "**/bundle.js" });
tool("glob/ignored-git", "searchTree", "glob", { pattern: "**/config" });
for (const maxResults of [1, 2, 5, 0, -1, "3", 1e9, null, "abc", 3.7]) {
  tool(`glob/maxResults-${String(maxResults)}`, "searchTree", "glob", {
    pattern: "**/*",
    maxResults,
  });
}
tool("glob/over-budget", "searchTree", "glob", { pattern: "wide/*.ts", maxResults: 500 });
tool("glob/over-budget-small-max", "searchTree", "glob", { pattern: "wide/*.ts", maxResults: 3 });
tool("glob/extra-read-root", "searchTree", "glob", { pattern: "*.ts" }, { extraReadRoots: ["."] });

// ---- grep（executeTool）----
const GREP_PATTERNS = ["needle", "alpha", "NEEDLE", "no-such-token", "中", "^const", "needle$"];
for (const pattern of GREP_PATTERNS) {
  tool(`grep/${pattern.replace(/[^a-z0-9一-鿿]+/gi, "-")}`, "searchTree", "grep", { pattern });
}
tool("grep/empty-pattern", "searchTree", "grep", { pattern: "" });
tool("grep/missing-pattern", "searchTree", "grep", {});
tool("grep/invalid-regex", "searchTree", "grep", { pattern: "a(" });
tool("grep/invalid-regex-2", "searchTree", "grep", { pattern: "[z-a]" });
tool("grep/fixed", "searchTree", "grep", { pattern: "a(", fixed: true });
tool("grep/fixed-false", "searchTree", "grep", { pattern: "needle", fixed: false });
tool("grep/fixed-string-value", "searchTree", "grep", { pattern: "needle", fixed: "true" });
tool("grep/case-insensitive", "searchTree", "grep", { pattern: "NEEDLE", caseSensitive: false });
tool("grep/case-sensitive", "searchTree", "grep", { pattern: "NEEDLE", caseSensitive: true });
tool("grep/case-string-value", "searchTree", "grep", { pattern: "NEEDLE", caseSensitive: "false" });
for (const contextLines of [0, 1, 2, 3, 10, 20, -1, "2", null, "abc"]) {
  tool(`grep/context-${String(contextLines)}`, "searchTree", "grep", { pattern: "needle", contextLines });
}
for (const maxResults of [1, 2, 5, 0, -1, "3", 1e9, null, 2.9]) {
  tool(`grep/maxResults-${String(maxResults)}`, "searchTree", "grep", { pattern: "needle", maxResults });
}
tool("grep/long-line", "searchTree", "grep", { pattern: "needle" });
tool("grep/subdir-target", "searchTree", "grep", { pattern: "needle", path: "sub" });
tool("grep/missing-target", "searchTree", "grep", { pattern: "needle", path: "nope" });
tool("grep/outside-target", "searchTree", "grep", { pattern: "needle", path: "../outside" });
tool("grep/outside-allowed", "searchTree", "grep", { pattern: "needle", path: "../outside" }, {
  allowOutsideWorkspace: true,
});
tool("grep/over-budget", "searchTree", "grep", { pattern: "needle", path: "wide", maxResults: 500 });
tool("grep/ignored-dirs", "searchTree", "grep", { pattern: "needle", path: "node_modules" });
tool("grep/extra-read-root", "searchTree", "grep", { pattern: "needle" }, { extraReadRoots: ["."] });

// ---- 直接调 searchGlob / searchGrep（不过 degrade）----
const directSearch = (id, op, workspace, args) => add({ id, op, workspace, args });
directSearch("searchGlob/hit", "searchGlob", "searchTree", { target: ".", pattern: "*.ts" });
directSearch("searchGlob/no-hit", "searchGlob", "searchTree", { target: ".", pattern: "nope-*" });
directSearch("searchGlob/empty-pattern", "searchGlob", "searchTree", { target: ".", pattern: "  " });
directSearch("searchGlob/maxResults-1", "searchGlob", "searchTree", {
  target: ".",
  pattern: "**/*",
  maxResults: 1,
});
directSearch("searchGlob/maxResults-huge", "searchGlob", "searchTree", {
  target: ".",
  pattern: "**/*",
  maxResults: 1e9,
});
directSearch("searchGlob/over-budget", "searchGlob", "searchTree", {
  target: "wide",
  pattern: "*.ts",
  maxResults: 500,
});
directSearch("searchGlob/subdir", "searchGlob", "searchTree", { target: "sub", pattern: "*" });
directSearch("searchGlob/outside", "searchGlob", "searchTree", {
  target: "../outside",
  pattern: "*",
});
directSearch("searchGlob/outside-allowed", "searchGlob", "searchTree", {
  target: "../outside",
  pattern: "*",
  allowOutsideWorkspace: true,
});
directSearch("searchGlob/extra-root", "searchGlob", "searchTree", {
  target: ".",
  pattern: "*.ts",
  extraRoots: ["."],
});
directSearch("searchGrep/hit", "searchGrep", "searchTree", { target: ".", pattern: "needle" });
directSearch("searchGrep/no-hit", "searchGrep", "searchTree", { target: ".", pattern: "zzz" });
directSearch("searchGrep/empty-pattern", "searchGrep", "searchTree", { target: ".", pattern: "" });
directSearch("searchGrep/invalid-regex", "searchGrep", "searchTree", { target: ".", pattern: "a(" });
directSearch("searchGrep/context", "searchGrep", "searchTree", {
  target: ".",
  pattern: "needle",
  options: { contextLines: 2 },
});
directSearch("searchGrep/maxResults-1", "searchGrep", "searchTree", {
  target: ".",
  pattern: "needle",
  options: { maxResults: 1 },
});
directSearch("searchGrep/over-budget", "searchGrep", "searchTree", {
  target: "wide",
  pattern: "needle",
  options: { maxResults: 500 },
});
directSearch("searchGrep/outside", "searchGrep", "searchTree", {
  target: "../outside",
  pattern: "needle",
});
directSearch("searchGrep/case-insensitive", "searchGrep", "searchTree", {
  target: ".",
  pattern: "NEEDLE",
  options: { caseSensitive: false },
});
directSearch("searchGrep/fixed", "searchGrep", "searchTree", {
  target: ".",
  pattern: "a(",
  options: { fixed: true },
});

// ---- read-state 往返 ----
const READ_STATE_CASES = [
  {
    id: "read-state/never-read",
    workspace: "readBasic",
    steps: [{ op: "changedSinceRead", path: "a-dir" }, { op: "captureVersion", path: "nope.txt" }],
  },
  {
    id: "read-state/record-then-unchanged",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "changedSinceRead", path: "one.txt" },
      { op: "captureVersion", path: "one.txt" },
    ],
  },
  {
    id: "read-state/external-append",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "append", text: "more" },
      { op: "changedSinceRead", path: "one.txt" },
      { op: "recordWrite", path: "one.txt" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/same-size-rewrite",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "rewrite-same-size", text: "SINGLE LINE NO NEWLIN" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/atomic-replace",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "replace-atomic", text: "replaced" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/touch-mtime",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "touch" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/deleted",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "delete" },
      { op: "changedSinceRead", path: "one.txt" },
      { op: "captureVersion", path: "one.txt" },
      { op: "recordWrite", path: "one.txt" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/recreated-same-content",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "recreate", text: "single line no newline" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/forget",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "append", text: "x" },
      { op: "changedSinceRead", path: "one.txt" },
      { op: "forget", path: "one.txt" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
  {
    id: "read-state/record-missing-is-a-no-op",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "nope.txt" },
      { op: "changedSinceRead", path: "nope.txt" },
      { op: "captureVersion", path: "nope.txt" },
    ],
  },
  {
    id: "read-state/two-files-are-independent",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "recordRead", path: "cjk.txt" },
      { op: "mutate", path: "one.txt", mode: "append", text: "x" },
      { op: "changedSinceRead", path: "one.txt" },
      { op: "changedSinceRead", path: "cjk.txt" },
    ],
  },
  {
    id: "read-state/record-write-on-missing-clears",
    workspace: "readBasic",
    steps: [
      { op: "recordRead", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "delete" },
      { op: "recordWrite", path: "one.txt" },
      { op: "mutate", path: "one.txt", mode: "recreate", text: "again" },
      { op: "changedSinceRead", path: "one.txt" },
    ],
  },
];
for (const entry of READ_STATE_CASES) add({ ...entry, op: "readState" });

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------
async function applyMutation(root, step) {
  const file = path.join(root, step.path.split("/").join(path.sep));
  switch (step.mode) {
    case "append":
      await fs.appendFile(file, step.text ?? "", "utf8");
      return;
    case "rewrite-same-size":
      await fs.writeFile(file, step.text ?? "", "utf8");
      return;
    case "replace-atomic": {
      const temp = `${file}.tmp-${process.pid}`;
      await fs.writeFile(temp, step.text ?? "", "utf8");
      await fs.rename(temp, file);
      return;
    }
    case "recreate":
      await fs.rm(file, { force: true });
      await fs.writeFile(file, step.text ?? "", "utf8");
      return;
    case "delete":
      await fs.rm(file, { force: true });
      return;
    case "touch": {
      // mtime 拨到 2 秒后：只动时间戳、不动内容与大小
      const future = new Date(Date.now() + 2000);
      await fs.utimes(file, future, future);
      return;
    }
    default:
      throw new Error(`unknown mutation: ${step.mode}`);
  }
}

async function runReadStateCase(entry, root) {
  const results = [];
  for (const step of entry.steps) {
    const file = path.join(root, step.path.split("/").join(path.sep));
    switch (step.op) {
      case "recordRead":
        await readState.recordRead(file);
        results.push("ok");
        break;
      case "recordWrite":
        await readState.recordWrite(file);
        results.push("ok");
        break;
      case "forget":
        readState.forget(file);
        results.push("ok");
        break;
      case "changedSinceRead":
        results.push(await readState.changedSinceRead(file));
        break;
      case "captureVersion": {
        const version = await readState.captureVersion(file);
        // 版本键含 inode 与纳秒 mtime，跨机器不可比；只钉「在 / 不在」与形状
        results.push(version === "absent" ? "absent" : version.split(":").length === 3 ? "present" : version);
        break;
      }
      case "mutate":
        await applyMutation(root, step);
        results.push("ok");
        break;
      default:
        throw new Error(`unknown read-state step: ${step.op}`);
    }
  }
  return results;
}

async function runCase(entry, index) {
  const base = path.join(os.tmpdir(), `meow-tool-read-${process.pid}`);
  const root = path.join(base, `case-${index}`);
  await fs.rm(root, { recursive: true, force: true });
  await buildWorkspace(entry.workspace, root);
  const realRoot = await fs.realpath(root);
  // 工作区外的越界用例会回显父目录的绝对路径：父目录也一起归一化，否则 PID 一变就红
  const roots = [
    [root, "<WS>"],
    [realRoot, "<WS>"],
    [base, "<BASE>"],
  ];
  const extraRoots = (entry.options?.extraReadRoots ?? []).map((value) =>
    path.isAbsolute(value) ? value : path.join(root, value),
  );

  try {
    if (entry.op === "tool") {
      const result = await executeTool(
        entry.tool,
        entry.input,
        root,
        buildOptions(entry.options ?? {}, extraRoots),
      );
      const tree = await walk(root);
      return {
        id: entry.id,
        op: entry.op,
        workspace: entry.workspace,
        tool: entry.tool,
        input: entry.input,
        options: entry.options ?? {},
        resultText: normalizeArtifacts(normalizeRoots(JSON.stringify(result), roots)),
        tree: {
          entries: tree.entries.map((value) => normalizeRoots(value, roots)),
          artifacts: tree.artifacts.map((artifact) => ({
            ...artifact,
            ...(artifact.content === undefined
              ? {}
              : { content: normalizeRoots(normalizeArtifacts(artifact.content), roots) }),
          })),
        },
      };
    }

    if (entry.op === "searchGlob") {
      let resultText;
      try {
        const result = await searchGlob(
          root,
          entry.args.target,
          entry.args.pattern,
          entry.args.maxResults,
          undefined,
          entry.args.allowOutsideWorkspace ?? false,
          entry.args.extraRoots?.map((value) => path.join(root, value)) ?? [],
        );
        resultText = normalizeArtifacts(normalizeRoots(JSON.stringify(result), roots));
      } catch (error) {
        resultText = normalizeRoots(`THREW: ${error.message}`, roots);
      }
      return { id: entry.id, op: entry.op, workspace: entry.workspace, args: entry.args, resultText };
    }

    if (entry.op === "searchGrep") {
      let resultText;
      try {
        const result = await searchGrep(
          root,
          entry.args.target,
          entry.args.pattern,
          entry.args.options ?? {},
          undefined,
          entry.args.allowOutsideWorkspace ?? false,
          entry.args.extraRoots?.map((value) => path.join(root, value)) ?? [],
        );
        resultText = normalizeArtifacts(normalizeRoots(JSON.stringify(result), roots));
      } catch (error) {
        resultText = normalizeRoots(`THREW: ${error.message}`, roots);
      }
      return { id: entry.id, op: entry.op, workspace: entry.workspace, args: entry.args, resultText };
    }

    if (entry.op === "readState") {
      const results = await runReadStateCase(entry, root);
      return {
        id: entry.id,
        op: entry.op,
        workspace: entry.workspace,
        steps: entry.steps,
        results,
      };
    }

    throw new Error(`unknown op: ${entry.op}`);
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
}

/** 收尾：清掉本进程留下的工作区根目录与 rg 配置文件。 */
async function cleanupRunArtifacts() {
  const base = path.join(os.tmpdir(), `meow-tool-read-${process.pid}`);
  await fs.rm(base, { recursive: true, force: true });
  await fs.rm(ripgrepConfig, { force: true });
}

const command = process.argv[2] ?? "record";
const recorded = [];
for (let index = 0; index < cases.length; index += 1) {
  recorded.push(await runCase(cases[index], index));
}

const payload = {
  meta: {
    node: process.version,
    platform: process.platform,
    ripgrepPath: ripgrepModule.rgPath,
    ripgrepConfig: "--sort=path",
    workspaces: WORKSPACES,
  },
  cases: recorded,
};

if (command === "record") {
  await fs.mkdir(fixturesDir, { recursive: true });
  await fs.writeFile(
    path.join(fixturesDir, "expected.json"),
    `${JSON.stringify(payload, null, 2)}\n`,
    "utf8",
  );
  await cleanupRunArtifacts();
  console.log(`recorded ${recorded.length} tool-read cases to meowcode-rs/fixtures/tool-read/expected.json`);
} else if (command === "check") {
  const stored = JSON.parse(await fs.readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored.cases) === JSON.stringify(recorded);
  console.log(same ? `${recorded.length} cases match` : "expected.json is stale");
  if (!same) {
    for (let index = 0; index < recorded.length; index += 1) {
      const left = JSON.stringify(stored.cases[index]);
      const right = JSON.stringify(recorded[index]);
      if (left !== right) {
        console.log(`  differs: ${recorded[index]?.id}`);
        break;
      }
    }
    process.exitCode = 1;
  }
  await cleanupRunArtifacts();
} else {
  throw new Error(`unknown command: ${command}`);
}
