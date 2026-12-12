#!/usr/bin/env node
/**
 * LSP 契约 fixtures（`meowcode-rs/fixtures/lsp/`）。
 *
 *   node scripts/rust-lsp-contract.mjs record   用 tsx 直接加载 `src/lsp/*.ts`（Node 源是唯一
 *                                               事实来源，不经过 dist），录出
 *                                               numbers / framing / path / file-url /
 *                                               config / format / process 七份 fixture
 *   node scripts/rust-lsp-contract.mjs check    重跑一遍并与已录制文件逐字节比对
 *
 * 进程档不依赖本机语言服务器：`meowcode-rs/fixtures/lsp/fake-lsp-server.mjs` 与
 * `fake-tsserver.mjs` 是说标准分帧 JSON-RPC 的本地假服务器，Node 与 Rust 各自拉起它，
 * 收发报文写进 `<cwd>/transcript.jsonl`，两侧测试逐条比对——initialize 结果、请求/响应、
 * 诊断推送、超时、断连、进程清理都在里面。
 *
 * 归一化：临时目录（`<ROOT>` / `<ROOT_URI>` / `<ROOT_FWD>`）与进程号（`<PID>`）在录制时
 * 就换成占位符，Rust 侧用自己的临时目录做同样的替换后逐字节比。
 */
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { existsSync, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { register } from "tsx/esm/api";

register();

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "lsp");
const fakeLsp = path.join(fixturesDir, "fake-lsp-server.mjs");
const fakeTsserver = path.join(fixturesDir, "fake-tsserver.mjs");

const framing = await import(pathToFileURL(path.join(repoRoot, "src/lsp/framing.ts")).href);
const config = await import(pathToFileURL(path.join(repoRoot, "src/lsp/config.ts")).href);
const format = await import(pathToFileURL(path.join(repoRoot, "src/lsp/format.ts")).href);
const { RpcConnection } = await import(
  pathToFileURL(path.join(repoRoot, "src/lsp/client.ts")).href
);
const { LspManager } = await import(
  pathToFileURL(path.join(repoRoot, "src/lsp/manager.ts")).href
);

const tempDirs = [];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function hex(buffer) {
  return Buffer.from(buffer).toString("hex");
}

function normalizeRoot(text, root) {
  const rootUri = pathToFileURL(root).href;
  // 录制的是 JSON 文本：反斜杠已经被转义成 `\\`，两种形态都要替换。
  const variants = [
    [rootUri, "<ROOT_URI>"],
    [root.replace(/\\/g, "/"), "<ROOT_FWD>"],
    [root, "<ROOT>"],
  ];
  let out = text;
  for (const [needle, replacement] of variants) {
    out = out.replaceAll(needle, replacement);
    out = out.replaceAll(JSON.stringify(needle).slice(1, -1), replacement);
  }
  return out.replace(/"processId":-?\d+/g, '"processId":"<PID>"');
}

/**
 * 临时工作区：目录名固定成 `<tmp>/meowcode-lsp-contract-<name>`。
 *
 * 固定名字是契约的一部分：`workspaceFolders[0].name` 就是 `basename(root)`，随机后缀会让
 * 两端的 transcript 对不上。Rust 侧用同一个名字（同一时刻不会并发跑录制与测试）。
 */
async function workspace(name, files = {}) {
  const root = path.join(os.tmpdir(), `meowcode-lsp-contract-${name}`);
  await rm(root, { recursive: true, force: true });
  await mkdir(root, { recursive: true });
  tempDirs.push(root);
  for (const [relative, content] of Object.entries(files)) {
    const target = path.join(root, relative);
    await mkdir(path.dirname(target), { recursive: true });
    if (content !== null) await writeFile(target, content, "utf8");
  }
  return root;
}

function errorKind(message) {
  if (message === "LSP message header is too large.") return "header-too-large";
  if (message === "LSP message is missing Content-Length.") return "missing-content-length";
  if (message.startsWith("Invalid LSP Content-Length: ")) return "invalid-content-length";
  return "invalid-json";
}

// ---------------------------------------------------------------------------
// numbers：JS 的数字写法（`String(n)` / `JSON.stringify`）
// ---------------------------------------------------------------------------
function recordNumbers() {
  const inputs = [
    "0",
    "-0",
    "1",
    "1.0",
    "1.5",
    "-2.5",
    "0.1",
    "100",
    "1e21",
    "1e20",
    "1e-7",
    "1e-6",
    "0.000001",
    "3.14159265358979",
    "123456789012345678901234567890",
    "9007199254740993",
    "9007199254740992",
    "-9007199254740993",
    "1e300",
    "5e-324",
    "-1e-7",
    "1.7976931348623157e308",
  ];
  return {
    inputs: inputs.map((input) => {
      const value = JSON.parse(input);
      return { input, string: String(value), json: JSON.stringify(value) };
    }),
  };
}

// ---------------------------------------------------------------------------
// framing：encodeFrame 与 FrameParser 的逐字节契约
// ---------------------------------------------------------------------------
function recordFraming() {
  const encodeInputs = [
    '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}',
    '{"a":1,"b":"中文😀"}',
    '{"n":1.0}',
    '{"n":1.5,"m":-0.5}',
    '{"nested":{"arr":[1,2,{"k":null}],"t":true}}',
    '{"s":"quote\\" back\\\\slash \\n tab\\t"}',
    "[]",
    '"plain"',
    "123",
    "null",
  ];

  const encode = encodeInputs.map((inputJson, index) => ({
    name: `encode-${index}`,
    inputJson,
    frameHex: hex(framing.encodeFrame(JSON.parse(inputJson))),
  }));

  const frame = (value) => framing.encodeFrame(value);
  const raw = (text) => Buffer.from(text, "utf8");
  const concat = (...buffers) => Buffer.concat(buffers);

  /** 跑一遍 parser，录下消息与错误。 */
  function parse(name, chunks) {
    const messages = [];
    const errors = [];
    const parser = new framing.FrameParser(
      (message) => messages.push(JSON.stringify(message)),
      (error) => errors.push({ kind: errorKind(error.message), message: error.message }),
    );
    for (const chunk of chunks) parser.feed(chunk);
    return { name, chunks: chunks.map(hex), messages, errors };
  }

  const first = frame({ a: 1 });
  const second = frame({ b: 2 });
  const third = frame({ c: 3 });
  const multibyte = frame({ text: "中文😀 tail" });
  const bodyWithSeparators = frame({ a: "x\r\n\r\ny\n\nz" });
  const big = Buffer.alloc(9000, 0x58); // 9000 个 'X'

  const parseCases = [
    parse("round-trip", [frame({ jsonrpc: "2.0", id: 1, result: { ok: true } })]),
    parse("two-frames-one-chunk", [concat(first, second)]),
    parse("three-frames-one-chunk", [concat(first, second, third)]),
    parse("split-across-three-chunks", [
      concat(first, second).subarray(0, 5),
      concat(first, second).subarray(5, first.length + 2),
      concat(first, second).subarray(first.length + 2),
    ]),
    parse("half-frame-then-rest", [
      multibyte.subarray(0, 12),
      multibyte.subarray(12, multibyte.length - 3),
      multibyte.subarray(multibyte.length - 3),
    ]),
    parse("utf8-split-inside-a-codepoint", [
      multibyte.subarray(0, 24),
      multibyte.subarray(24),
    ]),
    parse("zero-length-body", [raw("Content-Length: 0\r\n\r\n")]),
    parse("lf-only-separator", [raw('Content-Length: 2\n\n{}')]),
    parse("crlf-and-lf-mixed", [raw("X-A: 1\n\nContent-Length: 2\r\n\r\n{}")]),
    parse("case-insensitive-header", [raw("content-length: 2\r\n\r\n{}")]),
    parse("header-with-extra-spaces", [raw("Content-Length:    2\r\n\r\n{}")]),
    parse("second-header-line", [
      raw(
        "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: 2\r\n\r\n{}",
      ),
    ]),
    parse("content-length-not-at-line-start", [
      raw("X-Content-Length: 2\r\n\r\n"),
      frame({ ok: true }),
    ]),
    parse("non-numeric-length", [raw("Content-Length: abc\r\n\r\n{}")]),
    parse("negative-length", [raw("Content-Length: -1\r\n\r\n{}")]),
    parse("digits-then-junk", [raw("Content-Length: 2abc\r\n\r\n{}")]),
    parse("leading-zeros", [raw("Content-Length: 0002\r\n\r\n{}")]),
    parse("huge-length", [raw("Content-Length: 99999999999\r\n\r\n{}")]),
    parse("huge-length-clears-the-buffer", [
      raw("Content-Length: 99999999999\r\n\r\n"),
      frame({ ok: true }),
    ]),
    parse("length-above-max-frame", [raw("Content-Length: 16777217\r\n\r\n{}")]),
    parse("length-at-max-frame", [raw("Content-Length: 16777216\r\n\r\n{}")]),
    parse("header-too-large-without-separator", [big, frame({ ok: true })]),
    parse("header-too-large-with-separator", [concat(big, raw("\r\n\r\n{}"))]),
    parse("non-ascii-header", [raw("X-Note: é\r\nContent-Length: 2\r\n\r\n{}")]),
    parse("body-containing-separators", [bodyWithSeparators]),
    parse("invalid-json-then-valid", [raw("Content-Length: 3\r\n\r\n{ x"), frame({ ok: true })]),
    parse("batch-array", [frame([{ a: 1 }, { b: 2 }])]),
    parse("trailing-partial-header", [frame({ a: 1 }), raw("Content-Len")]),
    parse("empty-chunk", [Buffer.alloc(0)]),
  ];

  return { encode, parse: parseCases };
}

// ---------------------------------------------------------------------------
// path：path.win32 / path.posix 的逐条结果
// ---------------------------------------------------------------------------
function recordPath() {
  const unaryInputs = [
    "C:",
    "C:\\",
    "C:/a",
    "a1/b",
    "C:foo",
    "\\\\srv\\share\\x",
    "/a/b",
    "//a/b",
    "//a",
    "//a/",
    "//a/b/",
    "//a//b",
    "//",
    "a//b",
    "a/",
    "D:\\a\\b\\..\\c",
    "",
    ".",
    "..",
    "foo.ts",
    ".foo",
    "foo.",
    "a.b.c",
    "a..b",
    ".a.b",
    "foo..",
    "x/y.z",
    "a/b.",
    "...",
    "src\\deep\\nested\\file.tsx",
    "D:\\中文\\文件.ts",
  ];
  const relativePairs = [
    ["D:\\a\\b", "D:\\a\\c"],
    ["D:\\a", "D:\\b"],
    ["D:\\a", "C:\\a"],
    ["D:\\a\\b", "D:\\a"],
    ["D:\\a", "D:\\a\\b"],
    ["D:\\a", "D:\\a"],
    ["D:\\ab", "D:\\a"],
    ["D:\\a", "D:\\ab"],
    ["D:\\abc", "D:\\abd"],
    ["D:\\a\\b\\c", "D:\\a\\d"],
    ["D:\\a", "D:\\b\\c"],
    ["D:\\", "D:\\a"],
    ["D:\\a", "D:\\"],
    ["\\\\srv\\share\\a", "\\\\srv\\share\\b"],
    ["/a/b", "/a/c"],
    ["/a", "/b"],
    ["/a/b", "/a"],
    ["/a", "/a/b"],
    ["/ab", "/a"],
    ["/a", "/ab"],
    ["/a/b/c", "/a/d"],
    ["/a", "/b/c"],
    ["/", "/a"],
    ["/a", "/"],
  ];
  const joinArgs = [
    [".meowcode", "lsp.json"],
    ["a", "", "b"],
    ["//srv/share", "x"],
    ["//a", "b"],
    [],
    ["a", "\\\\b", "c"],
    ["/", "a"],
    ["D:\\root", "node_modules", "typescript", "lib", "tsserver.js"],
  ];
  // resolve 只录与 cwd 无关的绝对路径组合：cwd 相关的（相对路径、缺盘符的绝对路径）由
  // Rust 侧的单测覆盖——录制端与测试端的 cwd 本来就不一样。
  const resolveArgs = {
    win32: [
      ["D:\\a", "b", "c"],
      ["D:\\a\\b", "..", "c"],
      ["D:\\a", "/x"],
      ["D:\\a", "D:b"],
      ["\\\\srv\\share", "x"],
      ["a", "\\\\srv\\share\\x"],
    ],
    posix: [
      ["/a", "b", "c"],
      ["/a/b", "..", "c"],
      ["/x", "y"],
      ["/a", "/x"],
      ["/a", ".."],
    ],
  };

  const cases = [];
  for (const platform of ["win32", "posix"]) {
    const impl = path[platform];
    for (const input of unaryInputs) {
      cases.push({
        platform,
        op: "normalize",
        args: [input],
        result: impl.normalize(input),
      });
      cases.push({ platform, op: "isAbsolute", args: [input], result: impl.isAbsolute(input) });
      cases.push({ platform, op: "dirname", args: [input], result: impl.dirname(input) });
      cases.push({ platform, op: "basename", args: [input], result: impl.basename(input) });
      cases.push({ platform, op: "extname", args: [input], result: impl.extname(input) });
    }
    for (const args of joinArgs) {
      cases.push({ platform, op: "join", args, result: impl.join(...args) });
    }
    for (const args of resolveArgs[platform]) {
      cases.push({ platform, op: "resolve", args, result: impl.resolve(...args) });
    }
    for (const args of relativePairs) {
      cases.push({ platform, op: "relative", args, result: impl.relative(...args) });
    }
  }
  return { cases };
}

// ---------------------------------------------------------------------------
// file-url：pathToFileURL(p).href
// ---------------------------------------------------------------------------
function recordFileUrls() {
  const inputs = [
    "D:\\a.ts",
    "D:\\a b.ts",
    "D:\\中文.ts",
    "D:\\a{b}`c.ts",
    "D:\\a\"b<c>.ts",
    "D:\\a#b.ts",
    "D:\\a?b.ts",
    "D:\\a%b.ts",
    "D:\\a\\b\\c.ts",
    "D:\\emoji😀.ts",
    "D:\\tab\there.ts",
    "D:\\a[b]c.ts",
    "D:\\a^b.ts",
    "D:\\a|b.ts",
    "D:\\Users\\RUNNER~1\\a.ts",
  ];
  return {
    cases: inputs.map((input) => ({
      input,
      href: pathToFileURL(input, { windows: true }).href,
    })),
  };
}

// ---------------------------------------------------------------------------
// config：loadLspConfig / serverForFile / supportedExtensions
// ---------------------------------------------------------------------------
const CONFIG_FILES = [
  "a.ts",
  "a.tsx",
  "a.py",
  "a.go",
  "a.rs",
  "a.c",
  "a.fake",
  "a.unknown",
  "noext",
  ".ts",
  "A.TS",
  "a.PY",
];

async function recordConfig() {
  const cases = [
    { name: "missing-file", files: {} },
    { name: "empty-object", files: { ".meowcode/lsp.json": "{}" } },
    { name: "not-an-object", files: { ".meowcode/lsp.json": "[1,2]" } },
    { name: "null-config", files: { ".meowcode/lsp.json": "null" } },
    {
      name: "invalid-json",
      files: { ".meowcode/lsp.json": "{ not json" },
      exactWarnings: false,
    },
    {
      name: "disabled-and-timeout-clamped-high",
      files: {
        ".meowcode/lsp.json": JSON.stringify({ disabled: true, timeoutMs: 99000 }),
      },
    },
    {
      name: "timeout-clamped-low",
      files: { ".meowcode/lsp.json": JSON.stringify({ timeoutMs: 500 }) },
    },
    {
      name: "timeout-rounded",
      files: { ".meowcode/lsp.json": JSON.stringify({ timeoutMs: 2500.6 }) },
    },
    {
      name: "timeout-not-a-number",
      files: { ".meowcode/lsp.json": JSON.stringify({ timeoutMs: "5000" }) },
    },
    {
      name: "disabled-not-true",
      files: { ".meowcode/lsp.json": JSON.stringify({ disabled: "true" }) },
    },
    {
      name: "typescript",
      files: {
        ".meowcode/lsp.json": JSON.stringify({
          typescript: { disabled: true, serverPath: "  C:/ts/tsserver.js  " },
        }),
      },
    },
    {
      name: "typescript-blank-path",
      files: { ".meowcode/lsp.json": JSON.stringify({ typescript: { serverPath: "   " } }) },
    },
    {
      name: "typescript-array",
      files: { ".meowcode/lsp.json": JSON.stringify({ typescript: [] }) },
    },
    {
      name: "servers-custom",
      files: {
        ".meowcode/lsp.json": JSON.stringify({
          servers: {
            fake: {
              command: " node ",
              args: ["a", 1, "b"],
              extensions: [".FAKE", " ..foo ", "", 3],
              languageId: "  plaintext  ",
              rootMarkers: ["marker", 2],
              env: { A: "1", B: 2, C: "3" },
              initializationOptions: null,
            },
          },
        }),
      },
    },
    {
      name: "servers-override-builtin-keeps-position",
      files: {
        ".meowcode/lsp.json": JSON.stringify({
          servers: { pyright: { command: "custom-pyright", args: [], extensions: ["py"] } },
        }),
      },
    },
    {
      name: "servers-remove-builtin",
      files: { ".meowcode/lsp.json": JSON.stringify({ servers: { pyright: false } }) },
    },
    {
      name: "servers-invalid",
      files: {
        ".meowcode/lsp.json": JSON.stringify({
          servers: {
            emptyCommand: { command: "" },
            noExtensions: { command: "x" },
            emptyExtensions: { command: "x", extensions: [] },
            notAnObject: "nope",
            nullServer: null,
          },
        }),
      },
    },
    {
      name: "servers-array",
      files: { ".meowcode/lsp.json": JSON.stringify({ servers: [] }) },
    },
    {
      name: "everything",
      files: {
        ".meowcode/lsp.json": JSON.stringify({
          disabled: false,
          timeoutMs: 12345,
          typescript: { disabled: true, serverPath: "C:/ts/tsserver.js" },
          servers: {
            fake: { command: "fake-lsp", args: [], extensions: ["fake"] },
            pyright: false,
            gopls: { command: "gopls", args: [], extensions: ["go"] },
          },
        }),
      },
    },
  ];

  const recorded = [];
  for (const item of cases) {
    const root = await workspace(`config-${item.name}`, item.files);
    const warnings = [];
    const original = console.warn;
    console.warn = (...args) => warnings.push(args.join(" "));
    let loaded;
    try {
      loaded = await config.loadLspConfig(root);
    } finally {
      console.warn = original;
    }

    recorded.push({
      name: item.name,
      exactWarnings: item.exactWarnings !== false,
      files: item.files,
      config: JSON.stringify(loaded),
      warnings,
      warningKeys: warnings.map((warning) =>
        warning.startsWith("[lsp] ignored invalid server config: ")
          ? warning
          : "[lsp] ignored .meowcode/lsp.json",
      ),
      serverForFile: CONFIG_FILES.map((file) => ({
        file,
        result: JSON.stringify(config.serverForFile(loaded, file) ?? null),
      })),
      supportedExtensions: [...config.supportedExtensions(loaded)],
      isTypeScriptFile: CONFIG_FILES.map((file) => ({
        file,
        result: config.isTypeScriptFile(file),
      })),
    });
  }

  // findExecutable / resolveTypeScriptServer：机器相关，但录制与测试在同一台机器上跑。
  const tsRoot = await workspace("tsserver", {
    "node_modules/typescript/lib/tsserver.js": "// fake\n",
    "tsconfig.json": "{}\n",
  });
  const executableCases = [
    { command: process.execPath, expected: await config.findExecutable(process.execPath) },
    { command: "node", expected: await config.findExecutable("node") },
    {
      command: "meowcode-no-such-lsp-binary",
      expected: await config.findExecutable("meowcode-no-such-lsp-binary"),
    },
    { command: "   ", expected: await config.findExecutable("   ") },
  ];

  return {
    cases: recorded,
    executable: {
      pathEnv: process.env.PATH ?? "",
      pathext: process.env.PATHEXT ?? null,
      cases: executableCases.map((item) => ({
        command: item.command,
        expected: item.expected ?? null,
      })),
    },
    typescriptServer: {
      found: await config.resolveTypeScriptServer(tsRoot),
      foundRelative: path
        .relative(tsRoot, (await config.resolveTypeScriptServer(tsRoot)) ?? "")
        .split(path.sep)
        .join("/"),
      configuredPath: await config.resolveTypeScriptServer(
        tsRoot,
        path.join(tsRoot, "tsconfig.json"),
      ),
      missing: await config.resolveTypeScriptServer(
        await workspace("tsserver-missing", { "placeholder.txt": "x" }),
      ),
    },
  };
}

// ---------------------------------------------------------------------------
// format：formatDiagnosticLines / formatToolDiagnostics / formatLspFeedback
// ---------------------------------------------------------------------------
async function recordFormat() {
  const root = await workspace("format", { "keep.txt": "x" });
  const at = (relative) => path.join(root, relative);
  // 键序与 `toDiagnostics` 的对象字面量一致：file, line, column, severity, [code], message,
  // [source]——`kept` 会原样带回这些键，Rust 侧按同一顺序序列化。
  const diagnostic = (file, line, column, severity, message, extra = {}) => {
    const item = { file, line, column, severity };
    if (extra.code !== undefined) item.code = extra.code;
    item.message = message;
    if (extra.source !== undefined) item.source = extra.source;
    return item;
  };

  const lists = {
    empty: [],
    single: [diagnostic(at("a.ts"), 1, 2, "error", "boom", { code: "TS1", source: "ts" })],
    mixed: [
      diagnostic(at("a.ts"), 3, 4, "warning", "warn one"),
      diagnostic(at("a.ts"), 1, 1, "error", "err one", { code: "TS2" }),
      diagnostic(at("b.ts"), 2, 2, "error", "err two"),
    ],
    sameFileMany: Array.from({ length: 8 }, (_, index) =>
      diagnostic(at("a.ts"), index + 1, 1, "error", `err ${index + 1}`),
    ),
    manyFiles: Array.from({ length: 6 }, (_, index) =>
      diagnostic(at(`f${index}.ts`), 1, 1, index % 2 === 0 ? "error" : "warning", `m${index}`),
    ),
    outsideWorkspace: [
      // 故意不 resolve：保留 `..` 段，录制结果才与临时目录无关。
      diagnostic(`${root}\\..\\outside.ts`, 1, 1, "error", "outside"),
      diagnostic(at("inside.ts"), 2, 2, "error", "inside"),
    ],
    whitespace: [
      diagnostic(at("a.ts"), 1, 1, "error", "line\n\tbreak   and   space﻿"),
    ],
    longMessage: [diagnostic(at("a.ts"), 1, 1, "error", "x".repeat(400))],
    cjkEmoji: [
      diagnostic(at("中文😀.ts"), 1, 1, "error", "中文😀 message", { code: "TS3" }),
    ],
    numericLine: [diagnostic(at("a.ts"), 1.5, 2.25, "error", "float position")],
    emptyCode: [diagnostic(at("a.ts"), 1, 1, "error", "no code", { code: "" })],
    zeroCode: [diagnostic(at("a.ts"), 1, 1, "error", "zero code", { code: "0" })],
    sameAsWorkspace: [diagnostic(root, 1, 1, "error", "workspace itself")],
  };

  const cases = [];
  for (const [name, diagnostics] of Object.entries(lists)) {
    const options = { maxTotal: 20, maxPerFile: 5 };
    const formatted = format.formatDiagnosticLines(diagnostics, root, options);
    const result = {
      serverNames: name === "empty" ? [] : ["fake"],
      diagnostics,
      unavailable: name === "outsideWorkspace" ? "typescript: tsserver not found." : undefined,
    };
    const feedback = format.formatLspFeedback(result, root);
    const feedbackErrorsOnly = format.formatLspFeedback(
      result,
      root,
      (item) => item.severity === "error",
    );
    cases.push({
      name,
      workspace: "<ROOT>",
      diagnostics: JSON.parse(normalizeRoot(JSON.stringify(diagnostics), root)),
      options,
      formatted: {
        lines: formatted.lines.map((line) => normalizeRoot(line, root)),
        kept: JSON.parse(normalizeRoot(JSON.stringify(formatted.kept), root)),
        total: formatted.total,
        errors: formatted.errors,
        warnings: formatted.warnings,
        files: formatted.files,
        omitted: formatted.omitted,
      },
      toolMaxResults: 50,
      tool: normalizeRoot(format.formatToolDiagnostics(result, root, 50), root),
      toolMaxResultsSmall: 3,
      toolSmall: normalizeRoot(format.formatToolDiagnostics(result, root, 3), root),
      feedback: feedback === null ? null : normalizeRoot(feedback, root),
      feedbackErrorsOnly:
        feedbackErrorsOnly === null ? null : normalizeRoot(feedbackErrorsOnly, root),
    });
  }

  // maxMessageChars 单独一组：formatDiagnosticLines 的可选参数。
  const clipped = format.formatDiagnosticLines(
    lists.longMessage,
    root,
    { maxTotal: 5, maxPerFile: 5, maxMessageChars: 10 },
  );

  return {
    cases,
    clipped: {
      lines: clipped.lines.map((line) => normalizeRoot(line, root)),
      omitted: clipped.omitted,
    },
  };
}

// ---------------------------------------------------------------------------
// process：假语言服务器上的 initialize / 请求 / 诊断 / 超时 / 断连 / 清理
// ---------------------------------------------------------------------------
function readTranscript(root) {
  const file = path.join(root, "transcript.jsonl");
  if (!existsSync(file)) return [];
  return readFileSync(file, "utf8")
    .split("\n")
    .filter((line) => line.trim())
    .map((line) => JSON.parse(line))
    .map((entry) => (entry.event === "started" ? { event: "started", mode: entry.mode } : entry));
}

function isAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

async function waitForExit(pid, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!isAlive(pid)) return false;
    await sleep(50);
  }
  return true;
}

function transcriptPid(root) {
  const file = path.join(root, "transcript.jsonl");
  if (!existsSync(file)) return null;
  const first = readFileSync(file, "utf8").split("\n")[0];
  if (!first) return null;
  try {
    return JSON.parse(first).pid ?? null;
  } catch {
    return null;
  }
}

async function recordProcess() {
  const scenarios = [];

  // 1) 通用 LSP：didOpen → 诊断；didChange → 清空。
  {
    const root = await workspace("lsp-basic", {
      ".meowcode/lsp.json": JSON.stringify({
        servers: {
          fake: {
            command: process.execPath,
            args: [fakeLsp],
            extensions: ["fake"],
            languageId: "plaintext",
          },
        },
      }),
      "a.fake": "BAD\n",
    });
    const file = path.join(root, "a.fake");
    const manager = new LspManager();
    let first;
    let second;
    try {
      first = await manager.diagnose({ cwd: root, files: [file], timeoutMs: 15000 });
      await writeFile(file, "OK\n", "utf8");
      second = await manager.diagnose({ cwd: root, files: [file], timeoutMs: 15000 });
    } finally {
      manager.disposeAll();
    }
    const pid = transcriptPid(root);
    const alive = pid === null ? false : await waitForExit(pid);
    scenarios.push({
      name: "lsp-basic",
      result: normalizeRoot(JSON.stringify({ first, second }), root),
      transcript: readTranscript(root),
      aliveAfterDispose: alive,
    });
  }

  // 2) 服务器不推送诊断：manager 的 withTimeout 先到（1s）。
  {
    const root = await workspace("lsp-no-publish-times-out", {
      ".meowcode/lsp.json": JSON.stringify({
        servers: {
          fake: {
            command: process.execPath,
            args: [fakeLsp],
            extensions: ["fake"],
            languageId: "plaintext",
          },
        },
      }),
      "fixture-behavior.json": JSON.stringify({ mode: "no-publish" }),
      "a.fake": "BAD\n",
    });
    const manager = new LspManager();
    let result;
    try {
      result = await manager.diagnose({
        cwd: root,
        files: [path.join(root, "a.fake")],
        timeoutMs: 1000,
      });
    } finally {
      manager.disposeAll();
    }
    const pid = transcriptPid(root);
    scenarios.push({
      name: "lsp-no-publish-times-out",
      result: normalizeRoot(JSON.stringify(result), root),
      transcript: readTranscript(root),
      aliveAfterDispose: pid === null ? false : await waitForExit(pid),
    });
  }

  // 3) 命令不存在：降级成 unavailable，不拉起任何进程。
  {
    const root = await workspace("lsp-command-missing", {
      ".meowcode/lsp.json": JSON.stringify({
        servers: {
          missing: {
            command: "meowcode-no-such-lsp-binary",
            args: [],
            extensions: ["nope"],
          },
        },
      }),
      "a.nope": "x\n",
    });
    const manager = new LspManager();
    let result;
    try {
      result = await manager.diagnose({
        cwd: root,
        files: [path.join(root, "a.nope")],
        timeoutMs: 5000,
      });
    } finally {
      manager.disposeAll();
    }
    scenarios.push({
      name: "lsp-command-missing",
      result: normalizeRoot(JSON.stringify(result), root),
      transcript: readTranscript(root),
      aliveAfterDispose: false,
    });
  }

  // 4) tsserver 适配器。
  {
    const root = await workspace("tsserver-basic", {
      ".meowcode/lsp.json": JSON.stringify({
        typescript: { serverPath: fakeTsserver },
      }),
      "a.ts": "BAD\n",
    });
    const file = path.join(root, "a.ts");
    const manager = new LspManager();
    let first;
    let second;
    try {
      first = await manager.diagnose({ cwd: root, files: [file], timeoutMs: 15000 });
      await writeFile(file, "const ok = 1;\n", "utf8");
      second = await manager.diagnose({ cwd: root, files: [file], timeoutMs: 15000 });
    } finally {
      manager.disposeAll();
    }
    const pid = transcriptPid(root);
    scenarios.push({
      name: "tsserver-basic",
      result: normalizeRoot(JSON.stringify({ first, second }), root),
      transcript: readTranscript(root),
      aliveAfterDispose: pid === null ? false : await waitForExit(pid),
    });
  }

  // 5) RpcConnection 直连：initialize / 通知 / 服务端请求 / 请求响应。
  {
    const root = await workspace("rpc-basic", {
      "fixture-behavior.json": JSON.stringify({
        serverRequests: ["workspace/configuration", "window/showMessageRequest"],
      }),
    });
    const notifications = [];
    const requests = [];
    const exits = [];
    const connection = new RpcConnection({
      command: process.execPath,
      args: [fakeLsp],
      cwd: root,
      protocol: "jsonrpc",
      onRequest: (method, params) => {
        requests.push({ method, params });
        if (method === "workspace/configuration") {
          return (params?.items ?? []).map(() => null);
        }
        return null;
      },
      onNotification: (method, params) => notifications.push({ method, params }),
      onExit: (code, signal) => exits.push({ code, signal }),
    });
    const initialize = await connection.request(
      "initialize",
      { processId: process.pid, clientInfo: { name: "contract" }, rootUri: pathToFileURL(root).href },
      { timeoutMs: 5000 },
    );
    connection.notify("initialized", {});
    connection.notify("textDocument/didOpen", {
      textDocument: {
        uri: pathToFileURL(path.join(root, "a.fake")).href,
        languageId: "plaintext",
        version: 1,
        text: "BAD\n",
      },
    });
    const echo = await connection.request("echo", { a: 1 }, { timeoutMs: 5000 });
    await sleep(200);
    const stderr = connection.stderr;
    // dispose 之后的 exit 事件是异步的：先快照，结果才可复现。
    const exitsSnapshot = [...exits];
    connection.dispose();
    const pid = transcriptPid(root);
    scenarios.push({
      name: "rpc-basic",
      result: normalizeRoot(
        JSON.stringify({
          initialize,
          echo,
          notifications,
          requests,
          exits: exitsSnapshot,
          stderr,
        }),
        root,
      ),
      transcript: readTranscript(root),
      aliveAfterDispose: pid === null ? false : await waitForExit(pid),
    });
  }

  // 6) 请求超时 + 已取消的 signal。
  {
    const root = await workspace("rpc-timeout-and-abort", {
      "fixture-behavior.json": JSON.stringify({ hangMethods: ["hang"] }),
    });
    const connection = new RpcConnection({
      command: process.execPath,
      args: [fakeLsp],
      cwd: root,
      protocol: "jsonrpc",
    });
    await connection.request("initialize", {}, { timeoutMs: 5000 });
    const timedOut = await connection
      .request("hang", {}, { timeoutMs: 300 })
      .then(() => null)
      .catch((error) => ({ name: error.name, message: error.message }));

    const controller = new AbortController();
    controller.abort();
    const aborted = await connection
      .request("hang", {}, { timeoutMs: 5000, signal: controller.signal })
      .then(() => null)
      .catch((error) => ({ name: error.name, message: error.message }));

    const pendingController = new AbortController();
    const pending = connection
      .request("hang", {}, { timeoutMs: 5000, signal: pendingController.signal })
      .then(() => null)
      .catch((error) => ({ name: error.name, message: error.message }));
    setTimeout(() => pendingController.abort(), 100);
    const abortedWhilePending = await pending;

    connection.dispose();
    const pid = transcriptPid(root);
    scenarios.push({
      name: "rpc-timeout-and-abort",
      result: normalizeRoot(
        JSON.stringify({ timedOut, aborted, abortedWhilePending }),
        root,
      ),
      transcript: readTranscript(root),
      aliveAfterDispose: pid === null ? false : await waitForExit(pid),
    });
  }

  // 7) 服务器中途退出：pending 请求以 exited 拒绝，之后的请求以 closed 拒绝。
  {
    const root = await workspace("rpc-disconnect", {
      "fixture-behavior.json": JSON.stringify({ mode: "exit-after", exitAfter: 2 }),
    });
    const exits = [];
    const connection = new RpcConnection({
      command: process.execPath,
      args: [fakeLsp],
      cwd: root,
      protocol: "jsonrpc",
      onExit: (code, signal) => exits.push({ code, signal }),
    });
    await connection.request("initialize", {}, { timeoutMs: 5000 });
    const pending = await connection
      .request("hang", {}, { timeoutMs: 5000 })
      .then(() => null)
      .catch((error) => ({ name: error.name, message: error.message }));
    await sleep(300);
    const afterExit = await connection
      .request("echo", {}, { timeoutMs: 5000 })
      .then(() => null)
      .catch((error) => ({ name: error.name, message: error.message }));
    const notifyAfterExit = (() => {
      try {
        connection.notify("textDocument/didOpen", {});
        return null;
      } catch (error) {
        return String(error);
      }
    })();
    connection.dispose();
    scenarios.push({
      name: "rpc-disconnect",
      result: normalizeRoot(JSON.stringify({ pending, afterExit, notifyAfterExit, exits }), root),
      transcript: readTranscript(root),
      aliveAfterDispose: false,
    });
  }

  return { scenarios };
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------
async function recordAll() {
  const files = {
    "numbers.json": recordNumbers(),
    "framing.json": recordFraming(),
    "path.json": recordPath(),
    "file-url.json": recordFileUrls(),
    "config.json": await recordConfig(),
    "format.json": await recordFormat(),
    "process.json": await recordProcess(),
  };
  return files;
}

function serialize(value) {
  return `${JSON.stringify(value, null, 2)}\n`;
}

function firstDifference(expected, actual) {
  const limit = Math.min(expected.length, actual.length);
  let offset = 0;
  while (offset < limit && expected[offset] === actual[offset]) offset += 1;
  return [
    `first difference at char ${offset} (expected ${expected.length} chars, actual ${actual.length} chars)`,
    `expected …${expected.slice(Math.max(0, offset - 60), offset + 60)}…`,
    `actual   …${actual.slice(Math.max(0, offset - 60), offset + 60)}…`,
  ].join("\n");
}

async function main() {
  const command = process.argv[2];
  try {
    const files = await recordAll();
    if (command === "record") {
      await mkdir(fixturesDir, { recursive: true });
      for (const [name, value] of Object.entries(files)) {
        await writeFile(path.join(fixturesDir, name), serialize(value), "utf8");
      }
      const counts = Object.entries(files)
        .map(([name, value]) => {
          const size =
            value.cases?.length ??
            value.parse?.length ??
            value.inputs?.length ??
            value.scenarios?.length ??
            0;
          return `${name}=${size}`;
        })
        .join(", ");
      console.log(`recorded lsp fixtures (${counts})`);
    } else if (command === "check") {
      let failed = false;
      for (const [name, value] of Object.entries(files)) {
        const target = path.join(fixturesDir, name);
        let expected;
        try {
          expected = await readFile(target, "utf8");
        } catch {
          console.error(`${name} is missing: run \`node scripts/rust-lsp-contract.mjs record\``);
          failed = true;
          continue;
        }
        const actual = serialize(value);
        if (actual !== expected) {
          console.error(`${name} drifted:\n${firstDifference(expected, actual)}`);
          failed = true;
        }
      }
      if (failed) process.exitCode = 1;
      else console.log("lsp fixtures match the Node implementation");
    } else {
      console.error("usage: node scripts/rust-lsp-contract.mjs <record|check>");
      process.exitCode = 1;
    }
  } finally {
    // taskkill /T 是异步的：Windows 上立刻 rmdir 会 EBUSY。
    await sleep(300);
    await Promise.all(
      tempDirs.map((dir) =>
        rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }).catch(
          () => undefined,
        ),
      ),
    );
  }
}

await main();
