#!/usr/bin/env node
/**
 * 视频 / PDF / 图片附件三条通道的契约 fixtures（`meowcode-rs/fixtures/tool-media/`）。
 *
 *   node scripts/rust-tool-media-contract.mjs record   用 Node 录契约表
 *   node scripts/rust-tool-media-contract.mjs check    重跑并与 expected.json 比对
 *
 * 覆盖：
 *  - `src/agent/video.ts`：`probeVideo` / `grabFrames` / `grabStoryboard` 与纯函数
 *    （`parseTimestamp` / `formatTimestamp` / `parseFfprobeJson` / `describeVideoMeta` /
 *    `ffmpegPath` / `ffprobePath` / `hasFfmpeg`）；
 *  - `src/agent/pdf.ts`：`readPdfText` / `readPdfBase64` / `readPdfPageCount` 与纯函数
 *    （`parsePageRange` / `isScanned` / `renderPdfText` / `pdfCacheDir`）；
 *  - `src/agent/tools.ts` 的 `read_video` / `show_video` 两个 case，以及 read_file 的
 *    PDF 分支与图片附件分支（`vision` / `shrinkImage` / `attachOversizedImage`）。
 *
 * 两条重要的录制口径：
 *  1. **不依赖本机有没有 ffmpeg**。纯逻辑与参数构造一律用注入的假 runner（它记录下
 *     每一次调用的 command/args —— 这就把 ffmpeg 命令行逐字节钉死），真实二进制维度
 *     单独探测：探测不到就写 `available: false`、`runs: []`（该维度标成「未覆盖」）。
 *  2. **PDF 的默认 loader 是 pdfjs（JS 库）**。这里用与 `defaultLoader` 完全相同的参数
 *     抽一遍页文本写进 fixtures，并**自检**：把这份页文本喂回注入 loader 必须得到与
 *     默认 loader 完全相同的 `readPdfText` 结果，否则录制直接失败。Rust 侧据此用
 *     「fixture 页文本 loader」复现 wrapper 行为，而 pdfjs 本身不移植。
 *
 * 路径一律归一化成 `<WS>` / `<OUT>` / `<TMP>` / `meowcode-video-<uuid>` 占位符，
 * Rust 侧对自己的临时目录做同样的替换后再逐字节比。
 */
import { createHash } from "node:crypto";
import { promises as fs, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const fixturesDir = path.join(repoRoot, "meowcode-rs", "fixtures", "tool-media");
const assetsDir = path.join(fixturesDir, "assets");
const load = (relative) => import(pathToFileURL(path.join(repoRoot, relative)).href);

const video = await load("dist/agent/video.js");
const pdf = await load("dist/agent/pdf.js");
const tools = await load("dist/agent/tools.js");

const REAL_TMP = os.tmpdir();
const CANON_TMP = await fs.realpath(REAL_TMP).catch(() => REAL_TMP);

/** 当前用例的归一化根：录制期间由 withWorkspace 填。 */
let roots = [];

function normalize(value) {
  if (typeof value !== "string") return value;
  let text = value;
  for (const [raw, token] of roots) {
    if (!raw) continue;
    text = text.split(raw).join(token);
    text = text.split(raw.replace(/\\/g, "/")).join(token);
  }
  text = text.replace(
    /meowcode-video-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g,
    "meowcode-video-<uuid>",
  );
  return text;
}

/** 深归一化：入参 / 选项 / 结果里都可能带绝对路径，录制值必须换成占位符。 */
function normalizeDeep(value) {
  if (typeof value === "string") return normalize(value);
  if (Array.isArray(value)) return value.map(normalizeDeep);
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = normalizeDeep(item);
    return out;
  }
  return value;
}

const json = (value) => (value === undefined ? null : JSON.parse(JSON.stringify(value)));
const jsonText = (value) => (value === undefined ? "<undefined>" : JSON.stringify(value));
/** 归一化后的对象 + 它的 `JSON.stringify`（键序与可选字段缺省都是契约）。 */
const normalized = (value) => {
  if (value === undefined) return { value: null, text: "<undefined>" };
  const deep = normalizeDeep(JSON.parse(JSON.stringify(value)));
  return { value: deep, text: JSON.stringify(deep) };
};

// ---------------------------------------------------------------------------
// 假 runner：按调用种类分派（-version / ffprobe / 渲染），并把渲染产物写到最后一个参数
// ---------------------------------------------------------------------------

const RENDER_BYTES = Buffer.from(
  Array.from({ length: 64 }, (_, index) => (index * 11 + 3) % 256),
);

const FFPROBE_JSON = JSON.stringify({
  streams: [
    {
      codec_type: "video",
      codec_name: "h264",
      width: 1920,
      height: 1080,
      avg_frame_rate: "30000/1001",
      r_frame_rate: "30000/1001",
    },
    { codec_type: "audio", codec_name: "aac" },
  ],
  format: { duration: "12.500000" },
});

/**
 * @param {{version?: object, probe?: object, renders?: object[]}} plan
 */
function makeRunner(plan) {
  const calls = [];
  const renders = [...(plan.renders ?? [])];
  let renderIndex = 0;
  const runner = async (command, args) => {
    calls.push({ command: normalize(command), args: args.map((arg) => normalize(arg)) });
    if (args.length === 1 && args[0] === "-version") {
      const spec = plan.version ?? { status: 0, stdout: "", stderr: "" };
      return { status: spec.status ?? null, stdout: spec.stdout ?? "", stderr: spec.stderr ?? "" };
    }
    if (args.includes("-show_format")) {
      const spec = plan.probe ?? { status: 0, stdout: FFPROBE_JSON, stderr: "" };
      return { status: spec.status ?? null, stdout: spec.stdout ?? "", stderr: spec.stderr ?? "" };
    }
    const spec = renders[renderIndex] ?? { status: 0 };
    renderIndex += 1;
    if (spec.status === 0 && spec.write !== false) {
      await fs.writeFile(args.at(-1), spec.bytes ? Buffer.from(spec.bytes, "base64") : RENDER_BYTES);
    }
    return { status: spec.status ?? null, stdout: "", stderr: spec.stderr ?? "" };
  };
  return { runner, calls };
}

// ---------------------------------------------------------------------------
// 工作区脚手架
// ---------------------------------------------------------------------------

const ASSET_NAMES = [
  "clip.mp4",
  "empty.mp4",
  "notvideo.txt",
  "text.pdf",
  "scan.pdf",
  "mixed.pdf",
  "pic.png",
  "pic.jpg",
  "pic.jpeg",
  "pic.webp",
  "pic.gif",
];

async function withWorkspace(task) {
  const base = await fs.mkdtemp(path.join(CANON_TMP, "meow-tool-media-"));
  const ws = path.join(base, "ws");
  const out = path.join(base, "outside");
  await fs.mkdir(ws, { recursive: true });
  await fs.mkdir(out, { recursive: true });
  for (const name of ASSET_NAMES) {
    await fs.copyFile(path.join(assetsDir, name), path.join(ws, name));
  }
  await fs.copyFile(path.join(assetsDir, "clip.mp4"), path.join(out, "outside.mp4"));
  await fs.mkdir(path.join(ws, "sub"), { recursive: true });
  await fs.copyFile(path.join(assetsDir, "clip.mp4"), path.join(ws, "sub", "nested.mp4"));
  await fs.copyFile(path.join(assetsDir, "pic.png"), path.join(ws, "sub", "nested.png"));
  await fs.copyFile(path.join(assetsDir, "text.pdf"), path.join(ws, "sub", "nested.pdf"));
  await fs.mkdir(path.join(ws, "adir"), { recursive: true });
  const previous = roots;
  roots = [
    [ws, "<WS>"],
    [out, "<OUT>"],
    [REAL_TMP, "<TMP>"],
    [CANON_TMP, "<TMP>"],
  ];
  try {
    return await task({ base, ws, out });
  } finally {
    roots = previous;
    await fs.rm(base, { recursive: true, force: true });
  }
}

/** 稀疏文件：只为了让 stat().size 越界，不真的写盘。 */
async function makeSparse(file, size) {
  const handle = await fs.open(file, "w");
  try {
    await handle.truncate(size);
  } finally {
    await handle.close();
  }
}

const sha256 = (buffer) => createHash("sha256").update(buffer).digest("hex");

// ---------------------------------------------------------------------------
// 0. node:path 语义（resolve_tool_path / display_path / extname 的地基）
// ---------------------------------------------------------------------------

/**
 * 两条路径通道（win32 / posix）都录：Rust 侧按 `cfg!(windows)` 选风格，但契约测试
 * 两种都跑，这样在非 Windows 机器上也不会因为「没录到」而漏测。
 * `resolve` 一律给绝对 base，避免录进本机 cwd。
 */
const PATH_CASES = [
  { id: "resolve-parent-inside", fn: "resolve", args: ["C:\\ws", "sub/../clip.mp4"] },
  { id: "resolve-outside", fn: "resolve", args: ["C:\\ws", "../out/x.mp4"] },
  { id: "resolve-dot", fn: "resolve", args: ["C:\\ws", "./clip.mp4"] },
  { id: "resolve-double-slash", fn: "resolve", args: ["C:\\ws", "sub//nested.mp4"] },
  { id: "resolve-absolute", fn: "resolve", args: ["C:\\ws", "D:\\x\\y.mp4"] },
  { id: "resolve-empty", fn: "resolve", args: ["C:\\ws", ""] },
  { id: "resolve-backslash", fn: "resolve", args: ["C:\\ws", "sub\\nested.mp4"] },
  { id: "resolve-deep-parent", fn: "resolve", args: ["C:\\ws", "..\\..\\x"] },
  { id: "resolve-trailing-slash", fn: "resolve", args: ["C:\\ws", "sub/"] },
  { id: "resolve-only-dots", fn: "resolve", args: ["C:\\ws", "."] },
  { id: "resolve-root", fn: "resolve", args: ["C:\\ws", "/"] },
  { id: "resolve-unc", fn: "resolve", args: ["C:\\ws", "\\\\server\\share\\x.mp4"] },
  { id: "resolve-mixed", fn: "resolve", args: ["C:/ws/", "sub/./a/../b.mp4"] },
  { id: "resolve-plain", fn: "resolve", args: ["C:\\ws", "clip.mp4"] },

  { id: "join-opt", fn: "join", args: ["/opt/bin", "ffprobe.exe"] },
  { id: "join-dot", fn: "join", args: [".", "ffprobe.exe"] },
  { id: "join-drive", fn: "join", args: ["C:\\tools\\bin", "ffprobe.exe"] },
  { id: "join-unc", fn: "join", args: ["\\\\server\\share", "ffprobe.exe"] },
  { id: "join-parent", fn: "join", args: ["a", "..", "b"] },
  { id: "join-empty-first", fn: "join", args: ["", "x"] },
  { id: "join-trailing-sep", fn: "join", args: ["a\\", "\\b"] },
  { id: "join-posix", fn: "join", args: ["/usr/local/bin", "ffprobe"] },

  { id: "dirname-opt", fn: "dirname", args: ["/opt/bin/ffmpeg"] },
  { id: "dirname-bare", fn: "dirname", args: ["ffmpeg"] },
  { id: "dirname-drive", fn: "dirname", args: ["C:\\tools\\bin\\ffmpeg.exe"] },
  { id: "dirname-root", fn: "dirname", args: ["C:\\"] },
  { id: "dirname-trailing", fn: "dirname", args: ["a\\b\\"] },
  { id: "dirname-empty", fn: "dirname", args: [""] },
  { id: "dirname-unc", fn: "dirname", args: ["\\\\server\\share\\ffmpeg.exe"] },
  { id: "dirname-slash-only", fn: "dirname", args: ["/"] },
  { id: "dirname-forward", fn: "dirname", args: ["a/b/c"] },

  { id: "basename-drive", fn: "basename", args: ["C:\\a\\b.mp4"] },
  { id: "basename-trailing", fn: "basename", args: ["C:\\a\\b\\"] },
  { id: "basename-root", fn: "basename", args: ["C:\\"] },
  { id: "basename-empty", fn: "basename", args: [""] },
  { id: "basename-dotted-dir", fn: "basename", args: ["a/b.c/d"] },
  { id: "basename-drive-relative", fn: "basename", args: ["C:foo"] },
  { id: "basename-sep-only", fn: "basename", args: ["a\\"] },
  { id: "basename-slash", fn: "basename", args: ["/"] },
  { id: "basename-plain", fn: "basename", args: ["clip.mp4"] },

  { id: "extname-plain", fn: "extname", args: ["a.mp4"] },
  { id: "extname-dotfile", fn: "extname", args: [".mp4"] },
  { id: "extname-trailing-dot", fn: "extname", args: ["a."] },
  { id: "extname-double-dot", fn: "extname", args: ["..mp4"] },
  { id: "extname-two-dots", fn: "extname", args: ["a.."] },
  { id: "extname-dot-a-dot", fn: "extname", args: [".a."] },
  { id: "extname-empty", fn: "extname", args: [""] },
  { id: "extname-dir-dot", fn: "extname", args: ["a/b.c/d"] },
  { id: "extname-dir-dot-backslash", fn: "extname", args: ["a\\b.c\\d"] },
  { id: "extname-space", fn: "extname", args: ["a.mp4 "] },
  { id: "extname-only-dots", fn: "extname", args: [".."] },
  { id: "extname-single-dot", fn: "extname", args: ["."] },
  { id: "extname-multi", fn: "extname", args: ["a...b"] },
  { id: "extname-none", fn: "extname", args: ["clip"] },
  { id: "extname-upper", fn: "extname", args: ["clip.MP4"] },
  { id: "extname-unicode", fn: "extname", args: ["clip.视频"] },

  { id: "relative-case", fn: "relative", args: ["C:\\A", "c:\\a\\b"] },
  { id: "relative-same", fn: "relative", args: ["C:\\a", "C:\\a"] },
  { id: "relative-parent", fn: "relative", args: ["C:\\a\\b", "C:\\a"] },
  { id: "relative-sibling", fn: "relative", args: ["C:\\a", "C:\\b"] },
  { id: "relative-diff-drive", fn: "relative", args: ["C:\\a", "D:\\b"] },
  { id: "relative-trailing", fn: "relative", args: ["C:\\a\\", "C:\\a\\b"] },
  { id: "relative-root", fn: "relative", args: ["C:\\", "C:\\a"] },
  { id: "relative-nested", fn: "relative", args: ["C:\\ws", "C:\\ws\\sub\\x.mp4"] },
  { id: "relative-deep", fn: "relative", args: ["C:\\ws\\a\\b", "C:\\ws\\c\\d"] },
  { id: "relative-up", fn: "relative", args: ["C:\\ws\\a\\b", "C:\\ws\\a"] },

  { id: "isAbsolute-drive", fn: "isAbsolute", args: ["C:\\a"] },
  { id: "isAbsolute-slash", fn: "isAbsolute", args: ["/a"] },
  { id: "isAbsolute-relative", fn: "isAbsolute", args: ["a/b"] },
  { id: "isAbsolute-drive-relative", fn: "isAbsolute", args: ["C:a"] },
  { id: "isAbsolute-unc", fn: "isAbsolute", args: ["\\\\server\\share"] },

  { id: "normalize-plain", fn: "normalize", args: ["C:\\ws\\sub\\..\\clip.mp4"] },
  { id: "normalize-dots", fn: "normalize", args: ["a/./b/../c"] },
  { id: "normalize-trailing", fn: "normalize", args: ["a/b/"] },
  { id: "normalize-empty", fn: "normalize", args: [""] },
  { id: "normalize-root", fn: "normalize", args: ["C:\\"] },
  { id: "normalize-double", fn: "normalize", args: ["a//b"] },
];

async function recordPathSemantics() {
  const nodePath = (await import("node:path")).default;
  const styles = { win32: nodePath.win32, posix: nodePath.posix };
  const cases = [];
  for (const item of PATH_CASES) {
    const entry = { id: item.id, fn: item.fn, args: item.args, win32: null, posix: null };
    for (const style of ["win32", "posix"]) {
      // posix 的 resolve 遇到非绝对参数会退到 process.cwd()，录进去就把本机路径钉死了；
      // 这几条只对 win32 有意义（Rust 侧也只在 Windows 上用到），标成「跳过」而不是假数据。
      if (style === "posix" && item.fn === "resolve") {
        entry[style] = { output: null, threw: null, skipped: "cwd-dependent" };
        continue;
      }
      let output;
      let threw = null;
      try {
        output = styles[style][item.fn](...item.args);
      } catch (error) {
        threw = error instanceof Error ? error.message : String(error);
      }
      entry[style] = threw === null ? { output: json(output), threw: null } : { output: null, threw };
    }
    cases.push(entry);
  }
  return cases;
}

// ---------------------------------------------------------------------------
// 1. video.ts 纯函数
// ---------------------------------------------------------------------------

const TIMESTAMP_INPUTS = [
  "",
  "   ",
  "0",
  "90",
  "90.5",
  "0.5",
  "00:03.2",
  "1:20.5",
  "00:01:30",
  "1:2:3",
  "0:0",
  "  12  ",
  "00:00:00.000",
  "12:60",
  "999999:59:59",
  "1:",
  ":1",
  "1:2:3:4",
  "a",
  "abc",
  "-1",
  "1:-2",
  "1:2.5.5",
  "1e3",
  "Infinity",
  "NaN",
  "0x10",
  "1.5:2",
  "1:2:3.5",
  "00:00:59.99",
  " 1 : 2 ",
];

const FORMAT_TIMESTAMP_INPUTS = [
  0,
  0.04,
  0.05,
  0.25,
  0.75,
  0.5,
  1.25,
  2.5,
  59.94,
  59.95,
  60,
  100.05,
  3599.9,
  3600,
  3661.5,
  86399.99,
  12345.678,
  -5,
];

const FFPROBE_CASES = [
  { id: "full", raw: FFPROBE_JSON, bytes: 1234 },
  { id: "no-streams", raw: JSON.stringify({ format: { duration: "1" } }), bytes: 10 },
  { id: "audio-only", raw: JSON.stringify({ streams: [{ codec_type: "audio" }], format: {} }), bytes: 10 },
  { id: "bad-json", raw: "not json at all", bytes: 10 },
  { id: "empty", raw: "", bytes: 10 },
  { id: "null", raw: "null", bytes: 10 },
  { id: "array", raw: "[]", bytes: 10 },
  { id: "no-duration", raw: JSON.stringify({ streams: [{ codec_type: "video", width: 4, height: 2 }] }), bytes: 7 },
  {
    id: "duration-text",
    raw: JSON.stringify({ streams: [{ codec_type: "video", width: 4, height: 2 }], format: { duration: "N/A" } }),
    bytes: 7,
  },
  {
    id: "duration-negative",
    raw: JSON.stringify({ streams: [{ codec_type: "video", width: 4, height: 2 }], format: { duration: "-3.5" } }),
    bytes: 7,
  },
  {
    id: "fps-avg",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, avg_frame_rate: "24000/1001", r_frame_rate: "60/1" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-r-fallback",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, r_frame_rate: "60/1" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-none",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6 }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-den-zero",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, avg_frame_rate: "0/0" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-zero-numerator",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, avg_frame_rate: "0/1" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-integer",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, avg_frame_rate: "25/1" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-no-slash",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, avg_frame_rate: "30" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "fps-tie-round",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 8, height: 6, avg_frame_rate: "25025/1000" }],
      format: { duration: "2" },
    }),
    bytes: 99,
  },
  {
    id: "missing-dimensions",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", codec_name: "vp9" }],
      format: { duration: "0" },
    }),
    bytes: 5,
  },
  {
    id: "no-codec-name",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 1, height: 1 }],
      format: { duration: "1" },
    }),
    bytes: 5,
  },
  {
    id: "empty-codec-name",
    raw: JSON.stringify({
      streams: [{ codec_type: "video", width: 1, height: 1, codec_name: "" }],
      format: { duration: "1" },
    }),
    bytes: 5,
  },
  {
    id: "two-video-streams",
    raw: JSON.stringify({
      streams: [
        { codec_type: "video", codec_name: "first", width: 10, height: 20 },
        { codec_type: "video", codec_name: "second", width: 30, height: 40 },
      ],
      format: { duration: "3" },
    }),
    bytes: 5,
  },
  {
    id: "streams-not-array",
    raw: JSON.stringify({ streams: { codec_type: "video" }, format: { duration: "1" } }),
    bytes: 5,
  },
  { id: "zero-bytes", raw: FFPROBE_JSON, bytes: 0 },
];

const DESCRIBE_CASES = [
  { id: "full", meta: { durationSeconds: 12.5, width: 1920, height: 1080, fps: 29.97, hasAudio: true, bytes: 1572864, videoCodec: "h264" } },
  { id: "no-fps", meta: { durationSeconds: 1, width: 2, height: 3, hasAudio: false, bytes: 1024 } },
  { id: "no-codec", meta: { durationSeconds: 0, width: 0, height: 0, hasAudio: false, bytes: 0 } },
  { id: "gigabytes", meta: { durationSeconds: 3600, width: 3840, height: 2160, fps: 60, hasAudio: true, bytes: 4 * 1024 ** 3, videoCodec: "hevc" } },
  { id: "kb-round", meta: { durationSeconds: 2, width: 1, height: 1, hasAudio: false, bytes: 1536 } },
  { id: "kb-floor", meta: { durationSeconds: 2, width: 1, height: 1, hasAudio: false, bytes: 1023 } },
  { id: "mb-tie", meta: { durationSeconds: 2, width: 1, height: 1, hasAudio: false, bytes: 1024 * 1024 * 1.25 } },
  { id: "zero-fps", meta: { durationSeconds: 2, width: 1, height: 1, fps: 0, hasAudio: false, bytes: 10 } },
];

const BINARY_ENV_CASES = [
  { id: "default", ffmpeg: undefined, ffprobe: undefined },
  { id: "ffmpeg-empty", ffmpeg: "", ffprobe: undefined },
  { id: "ffmpeg-blank", ffmpeg: "   ", ffprobe: undefined },
  { id: "ffmpeg-padded", ffmpeg: "  /opt/bin/ffmpeg  ", ffprobe: undefined },
  { id: "ffmpeg-literal", ffmpeg: "ffmpeg", ffprobe: undefined },
  { id: "ffmpeg-abs", ffmpeg: "C:\\tools\\bin\\ffmpeg.exe", ffprobe: undefined },
  { id: "ffmpeg-abs-posix", ffmpeg: "/usr/local/bin/ffmpeg", ffprobe: undefined },
  { id: "ffmpeg-bare-name", ffmpeg: "myffmpeg", ffprobe: undefined },
  { id: "ffprobe-explicit", ffmpeg: undefined, ffprobe: "  /opt/bin/ffprobe  " },
  { id: "ffprobe-blank", ffmpeg: "C:\\tools\\ffmpeg.exe", ffprobe: "   " },
  { id: "ffprobe-both", ffmpeg: "C:\\tools\\ffmpeg.exe", ffprobe: "D:\\other\\probe.exe" },
];

async function recordVideoPure() {
  const parseTimestamp = TIMESTAMP_INPUTS.map((input) => {
    const output = video.parseTimestamp(input);
    return { input, output: json(output), isUndefined: output === undefined };
  });

  const formatTimestamp = FORMAT_TIMESTAMP_INPUTS.map((input) => ({
    input,
    output: video.formatTimestamp(input),
  }));

  const parseFfprobeJson = FFPROBE_CASES.map((item) => {
    let output;
    let threw = null;
    try {
      output = video.parseFfprobeJson(item.raw, item.bytes);
    } catch (error) {
      threw = error instanceof Error ? error.message : String(error);
    }
    return {
      id: item.id,
      raw: item.raw,
      bytes: item.bytes,
      output: json(output),
      outputJson: threw === null ? jsonText(output) : null,
      isUndefined: output === undefined,
      threw,
    };
  });

  const describeVideoMeta = DESCRIBE_CASES.map((item) => ({
    id: item.id,
    meta: item.meta,
    output: video.describeVideoMeta("clip.mp4", item.meta),
  }));

  const binaries = [];
  for (const item of BINARY_ENV_CASES) {
    const saved = { ffmpeg: process.env.MEOWCODE_FFMPEG, ffprobe: process.env.MEOWCODE_FFPROBE };
    if (item.ffmpeg === undefined) delete process.env.MEOWCODE_FFMPEG;
    else process.env.MEOWCODE_FFMPEG = item.ffmpeg;
    if (item.ffprobe === undefined) delete process.env.MEOWCODE_FFPROBE;
    else process.env.MEOWCODE_FFPROBE = item.ffprobe;
    binaries.push({
      id: item.id,
      ffmpegEnv: item.ffmpeg ?? null,
      ffprobeEnv: item.ffprobe ?? null,
      ffmpegPath: video.ffmpegPath(),
      ffprobePath: video.ffprobePath(),
    });
    if (saved.ffmpeg === undefined) delete process.env.MEOWCODE_FFMPEG;
    else process.env.MEOWCODE_FFMPEG = saved.ffmpeg;
    if (saved.ffprobe === undefined) delete process.env.MEOWCODE_FFPROBE;
    else process.env.MEOWCODE_FFPROBE = saved.ffprobe;
  }

  const hasFfmpeg = [];
  for (const item of [
    { id: "ok", version: { status: 0 } },
    { id: "nonzero", version: { status: 1 } },
    { id: "killed", version: { status: null } },
    { id: "signal", version: { status: null, stderr: "spawn ffmpeg ENOENT" } },
  ]) {
    const { runner, calls } = makeRunner({ version: item.version });
    const output = await video.hasFfmpeg(runner);
    hasFfmpeg.push({ id: item.id, version: item.version, calls, output });
  }

  return {
    constants: {
      storyboardFrames: video.STORYBOARD_FRAMES,
      maxFrames: video.MAX_FRAMES,
    },
    parseTimestamp,
    formatTimestamp,
    parseFfprobeJson,
    describeVideoMeta,
    binaries,
    hasFfmpeg,
  };
}

// ---------------------------------------------------------------------------
// 2. video.ts 三个入口（假 runner）
// ---------------------------------------------------------------------------

const LONG_STDERR = `x${"y".repeat(600)}`;

async function recordVideoRuns() {
  return withWorkspace(async ({ ws }) => {
    const clip = path.join(ws, "clip.mp4");
    const runs = [];

    const push = async (id, fn, args, plan) => {
      const { runner, calls } = makeRunner(plan);
      let result;
      let threw = null;
      try {
        if (fn === "probeVideo") result = await video.probeVideo(clip, "clip.mp4", runner);
        else if (fn === "grabStoryboard")
          result = await video.grabStoryboard(clip, "clip.mp4", args.options ?? {}, runner);
        else result = await video.grabFrames(clip, "clip.mp4", args.timestamps ?? [], runner);
      } catch (error) {
        threw = error instanceof Error ? error.message : String(error);
      }
      runs.push({
        id,
        fn,
        file: normalize(clip),
        name: "clip.mp4",
        options: args.options ?? null,
        timestamps: args.timestamps ?? null,
        runner: {
          version: plan.version ?? null,
          probe: plan.probe ?? null,
          renders: (plan.renders ?? []).map((spec) => ({
            status: spec.status ?? null,
            stderr: spec.stderr ?? "",
            write: spec.write !== false && spec.status === 0,
            bytes: spec.bytes ?? null,
          })),
        },
        calls,
        result: json(result),
        resultJson: threw === null ? jsonText(result) : null,
        threw,
      });
    };

    // --- probeVideo ---
    await push("probe-ok", "probeVideo", {}, {});
    await push("probe-ok-no-audio", "probeVideo", {}, {
      probe: {
        status: 0,
        stdout: JSON.stringify({
          streams: [{ codec_type: "video", codec_name: "vp9", width: 640, height: 360, avg_frame_rate: "24/1" }],
          format: { duration: "3.25" },
        }),
      },
    });
    await push("probe-missing-file", "probeVideo", {}, {});
    await push("probe-no-ffmpeg", "probeVideo", {}, { version: { status: null, stderr: "spawn ffmpeg ENOENT" } });
    await push("probe-ffprobe-fails", "probeVideo", {}, { probe: { status: 1, stdout: "", stderr: "boom" } });
    await push("probe-ffprobe-fails-long-stderr", "probeVideo", {}, {
      probe: { status: 1, stdout: "", stderr: LONG_STDERR },
    });
    await push("probe-ffprobe-fails-empty-stderr", "probeVideo", {}, { probe: { status: 1, stdout: "", stderr: "" } });
    await push("probe-ffprobe-killed", "probeVideo", {}, { probe: { status: null, stdout: "", stderr: "" } });
    await push("probe-no-video-stream", "probeVideo", {}, {
      probe: { status: 0, stdout: JSON.stringify({ streams: [{ codec_type: "audio" }], format: {} }) },
    });
    await push("probe-bad-json", "probeVideo", {}, { probe: { status: 0, stdout: "{oops" } });
    await push("probe-whitespace-stderr", "probeVideo", {}, {
      probe: { status: 1, stdout: "", stderr: "   \n  " },
    });
    // ffprobe 输出是 `null` / streams 不是数组 / 帧率不是字符串：Node 这里会抛 V8 的 TypeError，
    // 一路冒到 executeTool 的 catch。照录，Rust 侧要复刻同样的错误文案。
    await push("probe-null-stdout", "probeVideo", {}, { probe: { status: 0, stdout: "null" } });
    await push("probe-streams-object", "probeVideo", {}, {
      probe: { status: 0, stdout: JSON.stringify({ streams: { codec_type: "video" } }) },
    });
    await push("probe-rate-number", "probeVideo", {}, {
      probe: {
        status: 0,
        stdout: JSON.stringify({
          streams: [{ codec_type: "video", width: 2, height: 2, avg_frame_rate: 30 }],
          format: { duration: "1" },
        }),
      },
    });
    await push("probe-streams-null", "probeVideo", {}, {
      probe: { status: 0, stdout: JSON.stringify({ streams: null, format: { duration: "1" } }) },
    });

    // --- grabStoryboard ---
    await push("sb-default", "grabStoryboard", {}, {});
    await push("sb-range", "grabStoryboard", { options: { start: "00:00:01", end: "00:00:05" } }, {});
    await push("sb-numeric", "grabStoryboard", { options: { start: "1.5", end: "3" } }, {});
    await push("sb-start-only", "grabStoryboard", { options: { start: "2" } }, {});
    await push("sb-end-only", "grabStoryboard", { options: { end: "4" } }, {});
    await push("sb-end-beyond-duration", "grabStoryboard", { options: { end: "999" } }, {});
    await push("sb-invalid-start", "grabStoryboard", { options: { start: "nope" } }, {});
    await push("sb-invalid-end", "grabStoryboard", { options: { end: "nope" } }, {});
    await push("sb-empty-range", "grabStoryboard", { options: { start: "2", end: "2" } }, {});
    await push("sb-reversed-range", "grabStoryboard", { options: { start: "5", end: "2" } }, {});
    await push("sb-tiny-span", "grabStoryboard", { options: { start: "1", end: "1.05" } }, {});
    await push("sb-blank-start", "grabStoryboard", { options: { start: "", end: "5" } }, {});
    await push("sb-render-fails", "grabStoryboard", {}, { renders: [{ status: 1, stderr: "render exploded" }] });
    await push("sb-render-fails-long", "grabStoryboard", {}, { renders: [{ status: 1, stderr: LONG_STDERR }] });
    await push("sb-render-fails-empty-stderr", "grabStoryboard", {}, { renders: [{ status: 1, stderr: "" }] });
    await push("sb-render-silent", "grabStoryboard", {}, { renders: [{ status: 0, write: false }] });
    await push("sb-render-killed", "grabStoryboard", {}, { renders: [{ status: null, stderr: "killed" }] });
    await push("sb-zero-duration", "grabStoryboard", {}, {
      probe: {
        status: 0,
        stdout: JSON.stringify({
          streams: [{ codec_type: "video", width: 2, height: 2 }],
          format: { duration: "0" },
        }),
      },
    });
    await push("sb-no-ffmpeg", "grabStoryboard", {}, { version: { status: null } });
    await push("sb-missing-file", "grabStoryboard", {}, {});

    // --- grabFrames ---
    await push("fr-one", "grabFrames", { timestamps: ["1"] }, { renders: [{ status: 0 }] });
    await push("fr-two", "grabFrames", { timestamps: ["0", "1.5"] }, {
      renders: [{ status: 0 }, { status: 0 }],
    });
    await push("fr-four", "grabFrames", { timestamps: ["0", "1", "2", "3"] }, {
      renders: [{ status: 0 }, { status: 0 }, { status: 0 }, { status: 0 }],
    });
    await push("fr-empty", "grabFrames", { timestamps: [] }, {});
    await push("fr-five", "grabFrames", { timestamps: ["0", "1", "2", "3", "4"] }, {});
    await push("fr-invalid", "grabFrames", { timestamps: ["1", "nope"] }, {});
    await push("fr-past-end", "grabFrames", { timestamps: ["13"] }, {});
    await push("fr-exact-end", "grabFrames", { timestamps: ["12.5"] }, { renders: [{ status: 0 }] });
    await push("fr-duplicates", "grabFrames", { timestamps: ["1", "1"] }, {
      renders: [{ status: 0 }, { status: 0 }],
    });
    await push("fr-partial-fail", "grabFrames", { timestamps: ["0", "1", "2"] }, {
      renders: [{ status: 0 }, { status: 1, stderr: "second frame failed" }, { status: 0 }],
    });
    await push("fr-all-fail", "grabFrames", { timestamps: ["0", "1"] }, {
      renders: [{ status: 1, stderr: "nope" }, { status: 1, stderr: "still nope" }],
    });
    await push("fr-all-fail-empty-stderr", "grabFrames", { timestamps: ["0"] }, {
      renders: [{ status: 1, stderr: "" }],
    });
    await push("fr-all-fail-long-stderr", "grabFrames", { timestamps: ["0"] }, {
      renders: [{ status: 1, stderr: LONG_STDERR }],
    });
    await push("fr-silent-second", "grabFrames", { timestamps: ["0", "1"] }, {
      renders: [{ status: 0 }, { status: 0, write: false }],
    });
    await push("fr-zero-duration", "grabFrames", { timestamps: ["100"] }, {
      probe: {
        status: 0,
        stdout: JSON.stringify({
          streams: [{ codec_type: "video", width: 2, height: 2 }],
          format: { duration: "0" },
        }),
      },
      renders: [{ status: 0 }],
    });
    await push("fr-no-ffmpeg", "grabFrames", { timestamps: ["0"] }, { version: { status: null } });
    await push("fr-missing-file", "grabFrames", { timestamps: ["0"] }, {});
    await push("fr-blank-timestamp", "grabFrames", { timestamps: [""] }, {});

    // --- 文件不存在 / 目录 / 越界（probe 之前就返回） ---
    {
      const missing = path.join(ws, "nope.mp4");
      const { runner, calls } = makeRunner({});
      const result = await video.probeVideo(missing, "nope.mp4", runner);
      runs.push({
        id: "probe-nonexistent",
        fn: "probeVideo",
        file: normalize(missing),
        name: "nope.mp4",
        options: null,
        timestamps: null,
        runner: { version: null, probe: null, renders: [] },
        calls,
        result: json(result),
        resultJson: jsonText(result),
        threw: null,
      });
      const dir = path.join(ws, "adir");
      const second = makeRunner({});
      const dirResult = await video.probeVideo(dir, "adir", second.runner);
      runs.push({
        id: "probe-directory",
        fn: "probeVideo",
        file: normalize(dir),
        name: "adir",
        options: null,
        timestamps: null,
        runner: { version: null, probe: null, renders: [] },
        calls: second.calls,
        result: json(dirResult),
        resultJson: jsonText(dirResult),
        threw: null,
      });
    }

    return runs;
  });
}

// ---------------------------------------------------------------------------
// 3. 体积上限（稀疏文件）
// ---------------------------------------------------------------------------

async function recordVideoSizeLimit() {
  return withWorkspace(async ({ ws }) => {
    const cases = [];
    for (const [id, size] of [
      ["video-at-limit", 4 * 1024 * 1024 * 1024],
      ["video-over-limit", 4 * 1024 * 1024 * 1024 + 1],
      ["video-way-over", 5 * 1024 * 1024 * 1024],
    ]) {
      const file = path.join(ws, `${id}.mp4`);
      await makeSparse(file, size);
      const { runner, calls } = makeRunner({});
      const result = await video.probeVideo(file, `${id}.mp4`, runner);
      cases.push({
        id,
        size,
        calls,
        result: json(result),
        resultJson: jsonText(result),
      });
    }
    return cases;
  });
}

// ---------------------------------------------------------------------------
// 4. pdf.ts 纯函数
// ---------------------------------------------------------------------------

const PAGE_RANGE_CASES = [
  { id: "default-10", spec: undefined, total: 10 },
  { id: "default-25", spec: undefined, total: 25 },
  { id: "default-0", spec: undefined, total: 0 },
  { id: "default-1", spec: undefined, total: 1 },
  { id: "default-max-safe", spec: undefined, total: Number.MAX_SAFE_INTEGER },
  { id: "blank", spec: "", total: 5 },
  { id: "spaces", spec: "   ", total: 5 },
  { id: "single", spec: "3", total: 10 },
  { id: "range", spec: "1-5", total: 10 },
  { id: "list", spec: "1-3,7", total: 10 },
  { id: "list-spaced", spec: "1-3, 7", total: 10 },
  { id: "list-out-of-range", spec: "1-3,7", total: 5 },
  { id: "clamped", spec: "1-30", total: 5 },
  { id: "reversed", spec: "5-1", total: 10 },
  { id: "zero", spec: "0", total: 10 },
  { id: "zero-range", spec: "0-2", total: 10 },
  { id: "zero-zero", spec: "0-0", total: 10 },
  { id: "letters", spec: "abc", total: 10 },
  { id: "open-end", spec: "1-", total: 10 },
  { id: "open-start", spec: "-1", total: 10 },
  { id: "trailing-comma", spec: "1-3,", total: 10 },
  { id: "leading-comma", spec: ",1", total: 10 },
  { id: "inner-spaces", spec: "1 - 3", total: 10 },
  { id: "outer-spaces", spec: " 1 - 3 ", total: 10 },
  { id: "double-dash", spec: "1--3", total: 10 },
  { id: "decimal", spec: "1.5", total: 10 },
  { id: "over-cap-21", spec: "1-21", total: 100 },
  { id: "at-cap-20", spec: "1-20", total: 100 },
  { id: "over-cap-offset", spec: "20-40", total: 100 },
  { id: "duplicates", spec: "1,1,1", total: 10 },
  { id: "unsorted", spec: "3,1", total: 10 },
  { id: "none-exist", spec: "100", total: 10 },
  { id: "mixed-exist", spec: "1-3,100", total: 10 },
  { id: "huge", spec: "1-1000000", total: 10 },
  { id: "max-safe-range", spec: "1-3", total: Number.MAX_SAFE_INTEGER },
  { id: "cap-3", spec: "1-5", total: 10, cap: 3 },
  { id: "cap-3-ok", spec: "1-3", total: 10, cap: 3 },
  { id: "preliminary-cap", spec: "1-30", total: Number.MAX_SAFE_INTEGER, cap: 10_000 },
  { id: "preliminary-over-cap", spec: "1-10001", total: Number.MAX_SAFE_INTEGER, cap: 10_000 },
  { id: "unicode-digits", spec: "１-３", total: 10 },
  { id: "plus", spec: "+1", total: 10 },
];

const IS_SCANNED_CASES = [
  { id: "no-pages", stats: { pages: 3, chars: 0, emptyPages: 3, countedPages: 0 } },
  { id: "no-pages-with-chars", stats: { pages: 3, chars: 900, emptyPages: 0, countedPages: 0 } },
  { id: "sparse", stats: { pages: 3, chars: 60, emptyPages: 1, countedPages: 3 } },
  { id: "boundary", stats: { pages: 2, chars: 100, emptyPages: 0, countedPages: 2 } },
  { id: "just-below", stats: { pages: 2, chars: 99, emptyPages: 0, countedPages: 2 } },
  { id: "rich", stats: { pages: 2, chars: 5000, emptyPages: 0, countedPages: 2 } },
  { id: "one-page", stats: { pages: 1, chars: 49, emptyPages: 1, countedPages: 1 } },
];

const long = (length, unit = "a") => unit.repeat(length);

const RENDER_CASES = [
  {
    id: "basic",
    input: {
      name: "doc.pdf",
      stats: { pages: 2, chars: 30, emptyPages: 0, countedPages: 2 },
      requested: [1, 2],
      pages: [
        { page: 1, text: "Alpha page one" },
        { page: 2, text: "Bravo page two" },
      ],
    },
  },
  {
    id: "empty-page",
    input: {
      name: "doc.pdf",
      stats: { pages: 2, chars: 14, emptyPages: 1, countedPages: 2 },
      requested: [1, 2],
      pages: [
        { page: 1, text: "Alpha page one" },
        { page: 2, text: "   \n  " },
      ],
    },
  },
  {
    id: "page-budget",
    input: {
      name: "doc.pdf",
      stats: { pages: 1, chars: 20000, emptyPages: 0, countedPages: 1 },
      requested: [1],
      pages: [{ page: 1, text: long(20000) }],
    },
  },
  {
    id: "page-budget-cjk",
    input: {
      name: "doc.pdf",
      stats: { pages: 1, chars: 3000, emptyPages: 0, countedPages: 1 },
      requested: [1],
      pages: [{ page: 1, text: long(3000, "中") }],
    },
  },
  {
    id: "output-budget",
    input: {
      name: "doc.pdf",
      stats: { pages: 5, chars: 80000, emptyPages: 0, countedPages: 5 },
      requested: [1, 2, 3, 4, 5],
      pages: [1, 2, 3, 4, 5].map((page) => ({ page, text: long(16000) })),
    },
  },
  {
    id: "output-budget-no-more-pages",
    input: {
      name: "doc.pdf",
      stats: { pages: 5, chars: 80000, emptyPages: 0, countedPages: 5 },
      requested: [1, 2, 3, 4, 5],
      pages: [1, 2, 3, 4, 5].map((page) => ({ page, text: long(16000) })),
    },
  },
  {
    id: "continuation",
    input: {
      name: "doc.pdf",
      stats: { pages: 10, chars: 20, emptyPages: 0, countedPages: 2 },
      requested: [1, 2],
      pages: [
        { page: 1, text: "Alpha" },
        { page: 2, text: "Bravo" },
      ],
    },
  },
  {
    id: "continuation-far",
    input: {
      name: "doc.pdf",
      stats: { pages: 100, chars: 5, emptyPages: 0, countedPages: 1 },
      requested: [1],
      pages: [{ page: 1, text: "Alpha" }],
    },
  },
  {
    id: "no-pages",
    input: {
      name: "doc.pdf",
      stats: { pages: 0, chars: 0, emptyPages: 0, countedPages: 0 },
      requested: [],
      pages: [],
    },
  },
  {
    id: "requested-empty",
    input: {
      name: "doc.pdf",
      stats: { pages: 4, chars: 10, emptyPages: 0, countedPages: 2 },
      requested: [],
      pages: [
        { page: 2, text: "Alpha" },
        { page: 4, text: "Bravo" },
      ],
    },
  },
  {
    id: "custom-budget",
    input: {
      name: "doc.pdf",
      stats: { pages: 2, chars: 400, emptyPages: 0, countedPages: 2 },
      requested: [1, 2],
      pages: [
        { page: 1, text: long(400) },
        { page: 2, text: long(400) },
      ],
      budget: 100,
      pageBudget: 50,
    },
  },
  {
    id: "room-too-small",
    input: {
      name: "doc.pdf",
      stats: { pages: 2, chars: 800, emptyPages: 0, countedPages: 2 },
      requested: [1, 2],
      pages: [
        { page: 1, text: long(400) },
        { page: 2, text: long(400) },
      ],
      budget: 110,
      pageBudget: 1200,
    },
  },
  {
    id: "empty-page-over-budget",
    input: {
      name: "doc.pdf",
      stats: { pages: 3, chars: 16000, emptyPages: 2, countedPages: 3 },
      requested: [1, 2, 3],
      pages: [
        { page: 1, text: long(16000) },
        { page: 2, text: "" },
        { page: 3, text: "   " },
      ],
    },
  },
  {
    id: "mixed-cjk",
    input: {
      name: "doc.pdf",
      stats: { pages: 2, chars: 20, emptyPages: 0, countedPages: 2 },
      requested: [1, 2],
      pages: [
        { page: 1, text: "中文与 English 混排" },
        { page: 2, text: "emoji 😀 与代理对" },
      ],
    },
  },
];

async function recordPdfPure() {
  const parsePageRange = PAGE_RANGE_CASES.map((item) => {
    const output = pdf.parsePageRange(item.spec, item.total, item.cap);
    return {
      id: item.id,
      spec: item.spec ?? null,
      total: item.total,
      cap: item.cap ?? null,
      output: json(output),
      outputJson: jsonText(output),
    };
  });

  const isScanned = IS_SCANNED_CASES.map((item) => ({
    id: item.id,
    stats: item.stats,
    output: pdf.isScanned(item.stats),
  }));

  const renderPdfText = RENDER_CASES.map((item) => {
    const output = pdf.renderPdfText(item.input);
    return {
      id: item.id,
      input: item.input,
      output: json(output),
      outputJson: jsonText(output),
    };
  });

  const pdfCacheDir = [
    { id: "plain", workspace: "C:\\work\\proj" },
    { id: "trailing", workspace: "C:\\work\\proj\\" },
    { id: "posix", workspace: "/home/meow/proj" },
  ].map((item) => ({
    id: item.id,
    workspace: item.workspace,
    output: pdf.pdfCacheDir(item.workspace).split(path.sep).join("/"),
  }));

  return {
    constants: {
      maxPdfPages: pdf.MAX_PDF_PAGES,
      pdfTokensPerCall: pdf.PDF_TOKENS_PER_CALL,
      pdfTokensPerPage: pdf.PDF_TOKENS_PER_PAGE,
      scannedCharsPerPage: pdf.SCANNED_CHARS_PER_PAGE,
      maxPdfBytes: pdf.MAX_PDF_BYTES,
    },
    parsePageRange,
    isScanned,
    renderPdfText,
    pdfCacheDir,
  };
}

// ---------------------------------------------------------------------------
// 5. pdf.ts 三个入口（注入 loader）
// ---------------------------------------------------------------------------

/** 假 loader：按页返回文本，可指定某页抛错、整个 loader 抛错。 */
function makeLoader(spec) {
  const seen = { loads: 0, dataLengths: [], pageRequests: [] };
  const loader = async (data) => {
    seen.loads += 1;
    seen.dataLengths.push(data.byteLength);
    if (spec.throwLoad) throw new Error(spec.throwLoad);
    return {
      pageCount: spec.pageCount,
      async pageText(page) {
        seen.pageRequests.push(page);
        if (spec.throwPages?.includes(page)) throw new Error(`page ${page} exploded`);
        return spec.texts?.[page] ?? "";
      },
    };
  };
  return { loader, seen };
}

async function recordPdfRuns() {
  return withWorkspace(async ({ ws }) => {
    const runs = [];
    const textPdf = path.join(ws, "text.pdf");
    const scanPdf = path.join(ws, "scan.pdf");

    const push = async (id, options, loaderSpec, extra = {}) => {
      const { loader, seen } = makeLoader(loaderSpec);
      const result = await pdf.readPdfText({ ...options, loader });
      const shape = normalized(result);
      // Uint8Array 经 JSON.stringify 会变成 {"0":1,...}，Rust 侧没法直接还原成字节
      const recordable = { ...options, loader: undefined };
      if (recordable.data instanceof Uint8Array) recordable.data = Array.from(recordable.data);
      runs.push({
        id,
        options: normalizeDeep(json(recordable)),
        loader: json(loaderSpec),
        seen,
        ...extra,
        result: shape.value,
        resultJson: shape.text,
      });
      return result;
    };

    // --- 正常 / 扫描件 ---
    await push(
      "text-all-pages",
      { file: textPdf, name: "text.pdf" },
      { pageCount: 3, texts: { 1: "Alpha page one", 2: "Bravo page two", 3: "Charlie page three" } },
    );
    await push(
      "text-range",
      { file: textPdf, name: "text.pdf", pages: "2-3" },
      { pageCount: 3, texts: { 1: "Alpha", 2: "Bravo", 3: "Charlie" } },
    );
    await push(
      "text-list",
      { file: textPdf, name: "text.pdf", pages: "3,1" },
      { pageCount: 3, texts: { 1: "Alpha", 2: "Bravo", 3: "Charlie" } },
    );
    await push(
      "scanned",
      { file: scanPdf, name: "scan.pdf" },
      { pageCount: 2, texts: {} },
    );
    await push(
      "scanned-threshold",
      { file: scanPdf, name: "scan.pdf" },
      { pageCount: 1, texts: { 1: long(60) } },
    );
    await push(
      "just-under-threshold",
      { file: scanPdf, name: "scan.pdf" },
      { pageCount: 1, texts: { 1: long(49) } },
    );
    await push(
      "page-throws",
      { file: textPdf, name: "text.pdf" },
      { pageCount: 3, texts: { 1: "Alpha", 3: "Charlie" }, throwPages: [2] },
    );
    await push(
      "loader-throws",
      { file: textPdf, name: "text.pdf" },
      { pageCount: 0, throwLoad: "pdfjs exploded" },
    );
    await push(
      "zero-pages",
      { file: textPdf, name: "text.pdf" },
      { pageCount: 0, texts: {} },
    );
    await push(
      "range-beyond-doc",
      { file: textPdf, name: "text.pdf", pages: "1-30" },
      { pageCount: 2, texts: { 1: "Alpha", 2: "Bravo" } },
    );
    await push(
      "long-page",
      { file: textPdf, name: "text.pdf" },
      { pageCount: 1, texts: { 1: long(20000) } },
    );
    await push(
      "cjk-page",
      { file: textPdf, name: "text.pdf" },
      { pageCount: 1, texts: { 1: long(3000, "中") } },
    );

    // --- 参数错误（loader 之前就返回） ---
    await push(
      "invalid-range",
      { file: textPdf, name: "text.pdf", pages: "abc" },
      { pageCount: 3, texts: {} },
    );
    await push(
      "reversed-range",
      { file: textPdf, name: "text.pdf", pages: "5-1" },
      { pageCount: 3, texts: {} },
    );
    await push(
      "over-cap-range",
      { file: textPdf, name: "text.pdf", pages: "1-21" },
      { pageCount: 100, texts: {} },
    );
    await push(
      "missing-file",
      { file: path.join(ws, "nope.pdf"), name: "nope.pdf" },
      { pageCount: 1, texts: {} },
    );
    await push(
      "directory",
      { file: path.join(ws, "adir"), name: "adir" },
      { pageCount: 1, texts: {} },
    );

    // --- data 注入（跳过真实文件） ---
    await push(
      "data-injected",
      { file: path.join(ws, "does-not-matter.pdf"), name: "injected.pdf", data: new Uint8Array([1, 2, 3, 4, 5]) },
      { pageCount: 1, texts: { 1: "Injected" } },
    );

    // --- 缓存 ---
    {
      const cacheWs = path.join(ws, "cache-ws");
      await fs.mkdir(cacheWs, { recursive: true });
      const loaderSpec = { pageCount: 3, texts: { 1: "Alpha", 2: "Bravo", 3: "Charlie" } };
      const first = await push(
        "cache-miss",
        { file: textPdf, name: "text.pdf", workspace: cacheWs },
        loaderSpec,
      );
      const dir = pdf.pdfCacheDir(cacheWs);
      const files = (await fs.readdir(dir)).sort();
      const contents = {};
      for (const name of files) {
        contents[name] = await fs.readFile(path.join(dir, name), "utf8");
      }
      runs.push({
        id: "cache-layout",
        options: null,
        loader: null,
        seen: null,
        cacheDir: normalize(dir.split(path.sep).join("/")),
        files,
        contents,
        firstResultJson: jsonText(first),
      });
      // 第二次：同一个 loader 规格，但注入的 loader 不会被调用（命中缓存）
      const second = makeLoader(loaderSpec);
      const secondResult = await pdf.readPdfText({
        file: textPdf,
        name: "text.pdf",
        workspace: cacheWs,
        loader: second.loader,
      });
      runs.push({
        id: "cache-hit",
        options: normalizeDeep(json({ file: textPdf, name: "text.pdf", workspace: cacheWs })),
        loader: json(loaderSpec),
        seen: second.seen,
        result: normalized(secondResult).value,
        resultJson: normalized(secondResult).text,
      });
      // 缓存版本号不对 → 重新解析
      const badFile = path.join(dir, files[0]);
      const entry = JSON.parse(await fs.readFile(badFile, "utf8"));
      await fs.writeFile(badFile, JSON.stringify({ ...entry, version: 2 }), "utf8");
      const third = makeLoader(loaderSpec);
      const thirdResult = await pdf.readPdfText({
        file: textPdf,
        name: "text.pdf",
        workspace: cacheWs,
        loader: third.loader,
      });
      runs.push({
        id: "cache-version-mismatch",
        options: normalizeDeep(json({ file: textPdf, name: "text.pdf", workspace: cacheWs })),
        loader: json(loaderSpec),
        seen: third.seen,
        result: normalized(thirdResult).value,
        resultJson: normalized(thirdResult).text,
      });
      // 缓存内容损坏 → readJsonFile 抛错被吞掉，重新解析
      await fs.writeFile(badFile, "{not json", "utf8");
      const fourth = makeLoader(loaderSpec);
      const fourthResult = await pdf.readPdfText({
        file: textPdf,
        name: "text.pdf",
        workspace: cacheWs,
        loader: fourth.loader,
      });
      runs.push({
        id: "cache-corrupt",
        options: normalizeDeep(json({ file: textPdf, name: "text.pdf", workspace: cacheWs })),
        loader: json(loaderSpec),
        seen: fourth.seen,
        result: normalized(fourthResult).value,
        resultJson: normalized(fourthResult).text,
      });
      // 缓存里是空数组（非对象）→ version 读不到 → 视为无效
      await fs.writeFile(badFile, "[]", "utf8");
      const fifth = makeLoader(loaderSpec);
      const fifthResult = await pdf.readPdfText({
        file: textPdf,
        name: "text.pdf",
        workspace: cacheWs,
        loader: fifth.loader,
      });
      runs.push({
        id: "cache-array",
        options: normalizeDeep(json({ file: textPdf, name: "text.pdf", workspace: cacheWs })),
        loader: json(loaderSpec),
        seen: fifth.seen,
        result: normalized(fifthResult).value,
        resultJson: normalized(fifthResult).text,
      });
      // 缓存命中 + 页范围不同 → 键不同，重新解析
      const sixth = makeLoader(loaderSpec);
      const sixthResult = await pdf.readPdfText({
        file: textPdf,
        name: "text.pdf",
        pages: "2",
        workspace: cacheWs,
        loader: sixth.loader,
      });
      runs.push({
        id: "cache-other-range",
        options: normalizeDeep(json({ file: textPdf, name: "text.pdf", pages: "2", workspace: cacheWs })),
        loader: json(loaderSpec),
        seen: sixth.seen,
        result: normalized(sixthResult).value,
        resultJson: normalized(sixthResult).text,
      });
    }

    // --- readPdfBase64 / readPdfPageCount ---
    {
      const base64Cases = [];
      for (const [id, file] of [
        ["text", textPdf],
        ["scan", scanPdf],
        ["missing", path.join(ws, "nope.pdf")],
        ["directory", path.join(ws, "adir")],
      ]) {
        const output = await pdf.readPdfBase64(file);
        base64Cases.push({ id, output: output ?? null, isUndefined: output === undefined });
      }
      const pageCountCases = [];
      for (const [id, data, spec] of [
        ["ok", new Uint8Array([1, 2, 3]), { pageCount: 7, texts: {} }],
        ["zero", new Uint8Array([1, 2, 3]), { pageCount: 0, texts: {} }],
        ["throws", new Uint8Array([1, 2, 3]), { pageCount: 3, throwLoad: "boom" }],
        [
          "oversize",
          new Uint8Array(64 * 1024 * 1024 + 1),
          { pageCount: 3, texts: {} },
        ],
      ]) {
        const { loader } = makeLoader(spec);
        const output = await pdf.readPdfPageCount(data, loader);
        pageCountCases.push({
          id,
          output: output ?? null,
          isUndefined: output === undefined,
        });
      }
      runs.push({ id: "readPdfBase64", base64Cases, pageCountCases });
    }

    return runs;
  });
}

async function recordPdfSizeLimit() {
  return withWorkspace(async ({ ws }) => {
    const cases = [];
    for (const [id, size] of [
      ["pdf-at-limit", 64 * 1024 * 1024],
      ["pdf-over-limit", 64 * 1024 * 1024 + 1],
      ["pdf-way-over", 128 * 1024 * 1024],
    ]) {
      const file = path.join(ws, `${id}.pdf`);
      await makeSparse(file, size);
      const { loader } = makeLoader({ pageCount: 1, texts: { 1: "Alpha" } });
      const result = await pdf.readPdfText({ file, name: `${id}.pdf`, loader });
      cases.push({ id, size, result: normalized(result).value, resultJson: normalized(result).text });
    }
    return cases;
  });
}

// ---------------------------------------------------------------------------
// 6. pdfjs 页文本（Rust 侧的 fixture loader 用）+ 自检
// ---------------------------------------------------------------------------

async function extractPdfPages(file) {
  const specifier = "pdfjs-dist/legacy/build/pdf.mjs";
  const pdfjs = await import(specifier);
  const data = new Uint8Array(await fs.readFile(file));
  const doc = await pdfjs.getDocument({
    data: new Uint8Array(data),
    disableFontFace: true,
    isEvalSupported: false,
    useSystemFonts: true,
    verbosity: 0,
  }).promise;
  const pages = [];
  for (let page = 1; page <= doc.numPages; page += 1) {
    const target = await doc.getPage(page);
    const content = await target.getTextContent();
    const parts = [];
    for (const item of content.items) {
      if (typeof item.str !== "string") continue;
      parts.push(item.str);
      if (item.hasEOL) parts.push("\n");
    }
    pages.push({ page, text: parts.join("") });
  }
  return { pageCount: doc.numPages, pages, sha256: sha256(await fs.readFile(file)), bytes: data.byteLength };
}

async function recordPdfAssets() {
  const assets = {};
  for (const name of ["text.pdf", "scan.pdf", "mixed.pdf"]) {
    const file = path.join(assetsDir, name);
    assets[name] = await extractPdfPages(file);
    // 自检：把 pdfjs 抽出的页文本喂回注入 loader，必须与默认 loader 的结果完全一致。
    // 不一致就说明这份页文本不足以复现 pdfjs —— 录制直接失败，而不是产出一个假 fixture。
    const fixtureLoader = async () => ({
      pageCount: assets[name].pageCount,
      async pageText(page) {
        const hit = assets[name].pages.find((item) => item.page === page);
        return hit ? hit.text : "";
      },
    });
    for (const pages of [undefined, "1", "1-2"]) {
      const viaFixture = await pdf.readPdfText({
        file,
        name,
        pages,
        loader: fixtureLoader,
      });
      const viaDefault = await pdf.readPdfText({ file, name, pages });
      if (JSON.stringify(viaFixture) !== JSON.stringify(viaDefault)) {
        throw new Error(
          `pdfjs 页文本自检失败：${name} pages=${pages}\nfixture=${JSON.stringify(viaFixture)}\ndefault=${JSON.stringify(viaDefault)}`,
        );
      }
    }
  }
  return assets;
}

// ---------------------------------------------------------------------------
// 7. tools.ts：read_video / show_video
// ---------------------------------------------------------------------------

const BOGUS_FFMPEG = path.join(CANON_TMP, "meow-media-no-such-dir", "ffmpeg.exe");

async function recordReadVideo() {
  return withWorkspace(async ({ ws, out }) => {
    const cases = [];
    const run = async (id, input, options = {}, env = {}) => {
      const saved = { ffmpeg: process.env.MEOWCODE_FFMPEG, ffprobe: process.env.MEOWCODE_FFPROBE };
      if (env.MEOWCODE_FFMPEG === undefined) delete process.env.MEOWCODE_FFMPEG;
      else process.env.MEOWCODE_FFMPEG = env.MEOWCODE_FFMPEG;
      if (env.MEOWCODE_FFPROBE === undefined) delete process.env.MEOWCODE_FFPROBE;
      else process.env.MEOWCODE_FFPROBE = env.MEOWCODE_FFPROBE;
      let result;
      try {
        result = await tools.executeTool("read_video", input, ws, options);
      } finally {
        if (saved.ffmpeg === undefined) delete process.env.MEOWCODE_FFMPEG;
        else process.env.MEOWCODE_FFMPEG = saved.ffmpeg;
        if (saved.ffprobe === undefined) delete process.env.MEOWCODE_FFPROBE;
        else process.env.MEOWCODE_FFPROBE = saved.ffprobe;
      }
      cases.push({
        id,
        input: normalizeDeep(json(input)),
        options: normalizeDeep(json(options)),
        env: json(env),
        result: normalized(result).value,
        resultJson: normalized(result).text,
      });
    };

    const NO_FFMPEG = { MEOWCODE_FFMPEG: BOGUS_FFMPEG };

    await run("no-path", {});
    await run("null-input", null);
    await run("empty-path", { path: "" });
    await run("blank-path", { path: "   " });
    await run("non-string-path", { path: 123 });
    await run("object-path", { path: { a: 1 } });

    await run("meta-no-ffmpeg", { path: "clip.mp4" }, {}, NO_FFMPEG);
    await run("meta-default-mode", { path: "clip.mp4", mode: "meta" }, {}, NO_FFMPEG);
    await run("meta-non-string-mode", { path: "clip.mp4", mode: 123 }, {}, NO_FFMPEG);
    await run("unknown-mode", { path: "clip.mp4", mode: "nonsense" }, {}, NO_FFMPEG);
    await run("unknown-mode-vision", { path: "clip.mp4", mode: "nonsense" }, { vision: true }, NO_FFMPEG);

    await run("storyboard-no-vision", { path: "clip.mp4", mode: "storyboard" }, {}, NO_FFMPEG);
    await run("frames-no-vision", { path: "clip.mp4", mode: "frames" }, {}, NO_FFMPEG);
    await run(
      "storyboard-no-vision-with-range",
      { path: "clip.mp4", mode: "storyboard", start: "1", end: "2" },
      {},
      NO_FFMPEG,
    );
    await run(
      "frames-no-vision-with-timestamps",
      { path: "clip.mp4", mode: "frames", timestamps: ["1"] },
      {},
      NO_FFMPEG,
    );
    await run("storyboard-vision-no-ffmpeg", { path: "clip.mp4", mode: "storyboard" }, { vision: true }, NO_FFMPEG);
    await run("frames-vision-no-ffmpeg", { path: "clip.mp4", mode: "frames", timestamps: ["1"] }, { vision: true }, NO_FFMPEG);

    await run("missing-file", { path: "nope.mp4" }, {}, NO_FFMPEG);
    await run("directory", { path: "adir" }, {}, NO_FFMPEG);
    await run("nested-path", { path: "sub/nested.mp4" }, {}, NO_FFMPEG);
    await run("nested-path-backslash", { path: "sub\\nested.mp4" }, {}, NO_FFMPEG);
    await run("outside-relative", { path: "../outside/outside.mp4" }, {}, NO_FFMPEG);
    await run("outside-absolute", { path: path.join(out, "outside.mp4") }, {}, NO_FFMPEG);
    await run(
      "outside-absolute-allowed",
      { path: path.join(out, "outside.mp4") },
      { allowOutsideWorkspace: true },
      NO_FFMPEG,
    );
    await run(
      "outside-relative-allowed",
      { path: "../outside/outside.mp4" },
      { allowOutsideWorkspace: true },
      NO_FFMPEG,
    );
    await run("extra-root", { path: path.join(out, "outside.mp4") }, { extraReadRoots: [out] }, NO_FFMPEG);
    await run("dot-path", { path: "./clip.mp4" }, {}, NO_FFMPEG);
    await run("double-slash", { path: "sub//nested.mp4" }, {}, NO_FFMPEG);
    await run("parent-inside", { path: "sub/../clip.mp4" }, {}, NO_FFMPEG);
    await run("timestamps-non-array", { path: "clip.mp4", mode: "frames", timestamps: "1" }, { vision: true }, NO_FFMPEG);
    await run("timestamps-numbers", { path: "clip.mp4", mode: "frames", timestamps: [1, 2] }, { vision: true }, NO_FFMPEG);
    await run("start-non-string", { path: "clip.mp4", mode: "storyboard", start: 1, end: 2 }, { vision: true }, NO_FFMPEG);
    await run("empty-video", { path: "empty.mp4" }, {}, NO_FFMPEG);
    await run("text-file", { path: "notvideo.txt" }, {}, NO_FFMPEG);
    await run("pdf-as-video", { path: "text.pdf" }, {}, NO_FFMPEG);

    return cases;
  });
}

async function recordShowVideo() {
  return withWorkspace(async ({ ws, out }) => {
    const cases = [];
    const run = async (id, input, options = {}) => {
      const result = await tools.executeTool("show_video", input, ws, options);
      cases.push({
        id,
        input: normalizeDeep(json(input)),
        options: normalizeDeep(json(options)),
        result: normalized(result).value,
        resultJson: normalized(result).text,
      });
    };

    await run("no-path", {});
    await run("null-input", null);
    await run("empty-path", { path: "" });
    await run("blank-path", { path: "   " });
    await run("non-string-path", { path: 42 });
    await run("array-path", { path: ["a.mp4"] });

    for (const ext of ["mp4", "webm", "mov", "m4v", "ogv"]) {
      await run(`ext-${ext}`, { path: `clip.${ext}` });
    }
    await run("ext-upper", { path: "clip.MP4" });
    await run("ext-mixed", { path: "clip.Mp4" });
    await run("ext-upper-webm", { path: "clip.WebM" });
    await run("ext-upper-mov", { path: "clip.MOV" });
    await run("ext-avi", { path: "clip.avi" });
    await run("ext-mkv", { path: "clip.mkv" });
    await run("ext-mp3", { path: "clip.mp3" });
    await run("ext-mp4x", { path: "clip.mp4x" });
    await run("ext-with-space", { path: "clip.mp4 " });
    await run("no-ext", { path: "clip" });
    await run("dotfile", { path: ".mp4" });
    await run("double-dot", { path: "..mp4" });
    await run("trailing-dot", { path: "clip." });
    await run("double-dot-end", { path: "clip.." });
    await run("multi-dot", { path: "a.b.mp4" });
    await run("dot-in-dir", { path: "sub.d/clip" });
    await run("ext-only-dot", { path: "." });
    await run("unicode-ext", { path: "clip.视频" });
    await run("ext-with-underscore", { path: "clip.mp_4" });

    await run("ok", { path: "clip.mp4" });
    await run("ok-nested", { path: "sub/nested.mp4" });
    await run("ok-nested-backslash", { path: "sub\\nested.mp4" });
    await run("ok-dot", { path: "./clip.mp4" });
    await run("ok-parent-inside", { path: "sub/../clip.mp4" });
    await run("ok-upper-existing", { path: "CLIP.MP4" });
    await run("missing", { path: "nope.mp4" });
    await run("directory", { path: "adir" });
    await run("directory-with-ext", { path: "adir.mp4" });
    await run("empty-file", { path: "empty.mp4" });
    await run("outside-absolute", { path: path.join(out, "outside.mp4") });
    await run("outside-relative", { path: "../outside/outside.mp4" });
    await run("outside-not-found", { path: path.join(out, "nope.mp4") });
    await run("notvideo-txt", { path: "notvideo.txt" });
    await run("pdf", { path: "text.pdf" });

    return cases;
  });
}

// ---------------------------------------------------------------------------
// 8. tools.ts：read_file 的 PDF 分支
// ---------------------------------------------------------------------------

async function recordReadFilePdf() {
  return withWorkspace(async ({ ws }) => {
    const cases = [];
    const run = async (id, input, options = {}) => {
      const result = await tools.executeTool("read_file", input, ws, options);
      cases.push({
        id,
        input: normalizeDeep(json(input)),
        options: normalizeDeep(json(options)),
        result: normalized(result).value,
        resultJson: normalized(result).text,
      });
      return result;
    };

    await run("text-pdf", { path: "text.pdf" });
    await run("text-pdf-documents", { path: "text.pdf" }, { pdfDocuments: true });
    await run("text-pdf-documents-false", { path: "text.pdf" }, { pdfDocuments: false });
    await run("scan-pdf", { path: "scan.pdf" });
    await run("scan-pdf-documents", { path: "scan.pdf" }, { pdfDocuments: true });
    await run("scan-pdf-documents-false", { path: "scan.pdf" }, { pdfDocuments: false });
    await run("mixed-pdf", { path: "mixed.pdf" });
    await run("mixed-pdf-documents", { path: "mixed.pdf" }, { pdfDocuments: true });
    await run("text-pdf-range", { path: "text.pdf", pages: "2-3" });
    await run("text-pdf-single-page", { path: "text.pdf", pages: "2" });
    await run("scan-pdf-range-documents", { path: "scan.pdf", pages: "1" }, { pdfDocuments: true });
    await run("upper-ext", { path: "text.PDF" });
    await run("upper-ext-scan-documents", { path: "scan.PDF" }, { pdfDocuments: true });
    await run("nested", { path: "sub/nested.pdf" });
    await run("nested-documents", { path: "sub/nested.pdf" }, { pdfDocuments: true });
    await run("missing", { path: "nope.pdf" });
    await run("missing-documents", { path: "nope.pdf" }, { pdfDocuments: true });
    await run("directory", { path: "adir" });
    await run("invalid-range", { path: "text.pdf", pages: "abc" });
    await run("reversed-range", { path: "text.pdf", pages: "5-1" });
    await run("over-cap-range", { path: "text.pdf", pages: "1-21" });
    await run("range-out-of-doc", { path: "text.pdf", pages: "99" });
    await run("pages-non-string", { path: "text.pdf", pages: 2 });
    await run("pages-null", { path: "text.pdf", pages: null });
    await run("offset-limit-ignored", { path: "text.pdf", offset: 1, limit: 2 });
    await run("vision-does-not-matter", { path: "scan.pdf" }, { vision: true, pdfDocuments: true });
    // 非 PDF 扩展名：走文本路径（Rust 侧不接管，只记录 Node 的真实结果）
    await run("txt-delegated", { path: "notvideo.txt" });
    await run("png-delegated", { path: "pic.png" });
    await run("no-ext-delegated", { path: "notvideo" });

    // 同一工作区连读两次：第二次命中磁盘缓存
    await run("cache-first", { path: "text.pdf" });
    await run("cache-second", { path: "text.pdf" });

    return cases;
  });
}

// ---------------------------------------------------------------------------
// 9. tools.ts：read_file 的图片附件分支
// ---------------------------------------------------------------------------

async function recordReadFileImage() {
  return withWorkspace(async ({ ws }) => {
    const cases = [];
    const run = async (id, input, options = {}, shrinkSpec = null) => {
      const shrinkCalls = [];
      const shrinkImage = shrinkSpec
        ? async (request, signal) => {
            shrinkCalls.push({ request: json(request), hasSignal: signal !== undefined });
            if (shrinkSpec.throws) throw new Error(shrinkSpec.throws);
            return shrinkSpec.result;
          }
        : undefined;
      const result = await tools.executeTool("read_file", input, ws, {
        ...options,
        ...(shrinkImage ? { shrinkImage } : {}),
      });
      const shape = normalized(result);
      cases.push({
        id,
        input: normalizeDeep(json(input)),
        options: normalizeDeep(json({ ...options, shrinkImage: shrinkImage ? "<fn>" : undefined })),
        shrinkSpec: json(shrinkSpec),
        shrinkCalls: normalizeDeep(shrinkCalls),
        result: shape.value,
        resultJson: shape.text,
      });
    };

    const OVERSIZE = 4 * 1024 * 1024 + 1;
    const bigPng = path.join(ws, "big.png");
    await makeSparse(bigPng, OVERSIZE);
    const bigGif = path.join(ws, "big.gif");
    await makeSparse(bigGif, OVERSIZE);

    // --- vision 开：正常附图 ---
    for (const ext of ["png", "jpg", "jpeg", "webp", "gif"]) {
      await run(`attach-${ext}`, { path: `pic.${ext}` }, { vision: true });
    }
    await run("attach-upper", { path: "pic.PNG" }, { vision: true });
    await run("attach-mixed", { path: "pic.JpG" }, { vision: true });
    await run("attach-nested", { path: "sub/nested.png" }, { vision: true });
    await run("attach-dot", { path: "./pic.png" }, { vision: true });
    await run("attach-missing", { path: "nope.png" }, { vision: true });
    await run("attach-directory", { path: "adir" }, { vision: true });
    await run("attach-empty", { path: "empty.mp4" }, { vision: true });

    // --- vision 关：落到文本路径（Rust 侧不接管，只记录） ---
    await run("no-vision-png", { path: "pic.png" }, {});
    await run("no-vision-gif", { path: "pic.gif" }, {});
    await run("no-vision-with-shrink", { path: "pic.png" }, {}, {
      result: { ok: true, data: "AAAA", mimeType: "image/png", width: 10, height: 10, bytes: 100, originalWidth: 4000, originalHeight: 3000 },
    });

    // --- 超限：缩图成功 / 失败 / 缺省 ---
    await run("oversize-no-shrink", { path: "big.png" }, { vision: true });
    await run("oversize-shrink-ok", { path: "big.png" }, { vision: true }, {
      result: {
        ok: true,
        data: "c2hydW5r",
        mimeType: "image/jpeg",
        width: 1568,
        height: 1176,
        bytes: 2 * 1024 * 1024,
        originalWidth: 4000,
        originalHeight: 3000,
      },
    });
    await run("oversize-shrink-ok-no-mime", { path: "big.png" }, { vision: true }, {
      result: { ok: true, data: "c2hydW5r", width: 100, height: 50, bytes: 1024, originalWidth: 800, originalHeight: 600 },
    });
    await run("oversize-shrink-ok-partial", { path: "big.png" }, { vision: true }, {
      result: { ok: true, data: "c2hydW5r" },
    });
    await run("oversize-shrink-ok-zero-dims", { path: "big.png" }, { vision: true }, {
      result: { ok: true, data: "c2hydW5r", width: 0, height: 0, bytes: 0, originalWidth: 0, originalHeight: 0 },
    });
    await run("oversize-shrink-ok-no-data", { path: "big.png" }, { vision: true }, {
      result: { ok: true, width: 10, height: 10 },
    });
    await run("oversize-shrink-not-ok", { path: "big.png" }, { vision: true }, {
      result: { ok: false, error: "nativeImage said no" },
    });
    await run("oversize-shrink-not-ok-no-error", { path: "big.png" }, { vision: true }, {
      result: { ok: false },
    });
    await run("oversize-shrink-throws", { path: "big.png" }, { vision: true }, {
      throws: "shrinker crashed",
      result: null,
    });
    await run("oversize-shrink-throws-non-error", { path: "big.png" }, { vision: true }, {
      throws: "plain string",
      result: null,
    });
    await run("oversize-gif", { path: "big.gif" }, { vision: true }, {
      result: { ok: true, data: "Z2lm", mimeType: "image/gif", width: 100, height: 100, bytes: 4096, originalWidth: 2000, originalHeight: 2000 },
    });
    await run("oversize-at-limit", { path: "big.png" }, { vision: true });

    // --- 体积没超限但长边超限 ---
    await run("edge-shrink-exceeded", { path: "pic.png" }, { vision: true }, {
      result: {
        ok: true,
        data: "ZWRnZQ==",
        mimeType: "image/png",
        width: 1568,
        height: 880,
        bytes: 1024 * 512,
        originalWidth: 3840,
        originalHeight: 2160,
      },
    });
    await run("edge-shrink-width-only", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, data: "ZWRnZQ==", originalWidth: 2000, width: 1568, height: 880, bytes: 1024 },
    });
    await run("edge-shrink-height-only", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, data: "ZWRnZQ==", originalHeight: 2000, width: 800, height: 1568, bytes: 1024 },
    });
    await run("edge-shrink-not-exceeded", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, data: "ZWRnZQ==", width: 100, height: 100, bytes: 1024, originalWidth: 1568, originalHeight: 1568 },
    });
    await run("edge-shrink-just-over", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, data: "ZWRnZQ==", width: 1568, height: 1568, bytes: 1024, originalWidth: 1569, originalHeight: 1568 },
    });
    await run("edge-shrink-no-dims", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, data: "ZWRnZQ==", width: 100, height: 100, bytes: 1024 },
    });
    await run("edge-shrink-partial-output", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, data: "ZWRnZQ==", originalWidth: 4000, originalHeight: 3000 },
    });
    await run("edge-shrink-not-ok", { path: "pic.png" }, { vision: true }, {
      result: { ok: false, error: "no" },
    });
    await run("edge-shrink-no-data", { path: "pic.png" }, { vision: true }, {
      result: { ok: true, originalWidth: 4000, originalHeight: 3000, width: 100, height: 100 },
    });
    await run("edge-shrink-throws", { path: "pic.png" }, { vision: true }, {
      throws: "edge shrinker crashed",
      result: null,
    });

    return cases;
  });
}

// ---------------------------------------------------------------------------
// 10. 真实 ffmpeg 维度（先探测；探测不到就标未覆盖）
// ---------------------------------------------------------------------------

async function recordRealFfmpeg() {
  let available = false;
  let version = "";
  try {
    const { spawnSync } = await import("node:child_process");
    const probe = spawnSync(video.ffmpegPath(), ["-version"], { encoding: "utf8" });
    if (probe.status === 0) {
      available = true;
      version = (probe.stdout ?? "").split(/\r?\n/)[0] ?? "";
    }
  } catch {
    available = false;
  }
  if (!available) {
    return { available: false, version: "", runs: [], note: "本机没有 ffmpeg：真实二进制维度未覆盖" };
  }

  return withWorkspace(async ({ ws }) => {
    const clip = path.join(ws, "clip.mp4");
    const runs = [];
    const digest = (image) => ({
      mimeType: image.mimeType,
      bytes: Buffer.from(image.data, "base64").length,
      sha256: sha256(Buffer.from(image.data, "base64")),
    });

    const meta = await video.probeVideo(clip, "clip.mp4");
    runs.push({ id: "real-meta", result: json(meta), resultJson: jsonText(meta) });

    const storyboard = await video.grabStoryboard(clip, "clip.mp4");
    runs.push({
      id: "real-storyboard",
      result: json({ ...storyboard, images: storyboard.images?.map(digest) }),
      resultJson: jsonText({ ...storyboard, images: storyboard.images?.map(digest) }),
      output: storyboard.output,
    });

    const frames = await video.grabFrames(clip, "clip.mp4", ["0", "1"]);
    runs.push({
      id: "real-frames",
      result: json({ ...frames, images: frames.images?.map(digest) }),
      resultJson: jsonText({ ...frames, images: frames.images?.map(digest) }),
      output: frames.output,
    });

    const storyboardRange = await video.grabStoryboard(clip, "clip.mp4", { start: "0.5", end: "1.5" });
    runs.push({
      id: "real-storyboard-range",
      result: json({ ...storyboardRange, images: storyboardRange.images?.map(digest) }),
      resultJson: jsonText({ ...storyboardRange, images: storyboardRange.images?.map(digest) }),
      output: storyboardRange.output,
    });

    return { available: true, version, runs, note: "" };
  });
}

// ---------------------------------------------------------------------------
// 汇总
// ---------------------------------------------------------------------------

const expected = {
  meta: {
    platform: process.platform,
    node: process.version,
    assetsSha256: Object.fromEntries(
      ASSET_NAMES.map((name) => [name, sha256(readFileSync(path.join(assetsDir, name)))]),
    ),
  },
  pathSemantics: await recordPathSemantics(),
  video: {
    pure: await recordVideoPure(),
    runs: await recordVideoRuns(),
    sizeLimit: await recordVideoSizeLimit(),
  },
  pdf: {
    pure: await recordPdfPure(),
    runs: await recordPdfRuns(),
    sizeLimit: await recordPdfSizeLimit(),
    assets: await recordPdfAssets(),
  },
  tools: {
    readVideo: await recordReadVideo(),
    showVideo: await recordShowVideo(),
    readFilePdf: await recordReadFilePdf(),
    readFileImage: await recordReadFileImage(),
  },
  realFfmpeg: await recordRealFfmpeg(),
};

function require_buffer(file) {
  // 同步读：只在汇总 sha 时用一次
  return readFileSync(file);
}

const command = process.argv[2] ?? "record";
if (command === "record") {
  await fs.mkdir(fixturesDir, { recursive: true });
  await fs.writeFile(
    path.join(fixturesDir, "expected.json"),
    `${JSON.stringify(expected, null, 2)}\n`,
    "utf8",
  );
  const count =
    expected.pathSemantics.length +
    expected.video.pure.parseTimestamp.length +
    expected.video.pure.formatTimestamp.length +
    expected.video.pure.parseFfprobeJson.length +
    expected.video.pure.describeVideoMeta.length +
    expected.video.pure.binaries.length +
    expected.video.pure.hasFfmpeg.length +
    expected.video.runs.length +
    expected.video.sizeLimit.length +
    expected.pdf.pure.parsePageRange.length +
    expected.pdf.pure.isScanned.length +
    expected.pdf.pure.renderPdfText.length +
    expected.pdf.pure.pdfCacheDir.length +
    expected.pdf.runs.length +
    expected.pdf.sizeLimit.length +
    expected.tools.readVideo.length +
    expected.tools.showVideo.length +
    expected.tools.readFilePdf.length +
    expected.tools.readFileImage.length +
    expected.realFfmpeg.runs.length;
  console.log(`recorded tool-media contract (${count} cases) → meowcode-rs/fixtures/tool-media/expected.json`);
} else if (command === "check") {
  const stored = JSON.parse(await fs.readFile(path.join(fixturesDir, "expected.json"), "utf8"));
  const same = JSON.stringify(stored) === JSON.stringify(expected);
  console.log(same ? "tool-media recordings match Node" : "expected.json is stale");
  if (!same) process.exitCode = 1;
} else {
  throw new Error(`unknown command: ${command}`);
}
